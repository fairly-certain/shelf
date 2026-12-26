//! Fast search query parser supporting inline filters (`type:`, `lang:`, `app:`, `site:`,
//! `device:`, `is:saved`, `from:me`, `from:agent`, `has:page`, `is:away`, `after:`, `before:`, `-term`,
//! `"quoted phrases"`), removable filter chips, highlight-term extraction, diacritic folding, and
//! safe SQLite FTS5 `MATCH` compilation.

use std::str::FromStr;

use shelf_protocol::{CodeLanguage, ContentKind};

use crate::page::site_filter;

/// Inline removable filter chip parsed from a search query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryChip {
    /// Canonical filter prefix (for example `"type"`, `"lang"`, `"app"`, `"site"`).
    pub prefix: &'static str,
    /// Normalised filter value (for example `"rust"`, `"github.com"`, `"saved"`).
    pub value: String,
    /// Exact raw token as typed in the search input, used to remove the chip cleanly.
    pub raw_token: String,
    /// Short human-readable label for rendering in the search bar.
    pub label: String,
}

/// Union (OR) source-origin filter. Empty means no source restriction.
/// When one or more flags are set, a clip matches if ANY enabled source matches.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SourceFilter {
    pub web: bool,
    pub agent: bool,
    pub other_device: bool,
}

impl SourceFilter {
    /// Returns `true` when no source origin filter is active.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        !self.web && !self.agent && !self.other_device
    }

    /// Returns `true` when at least one source origin flag is set.
    #[must_use]
    pub const fn any(self) -> bool {
        !self.is_empty()
    }

    /// Returns the union (logical OR) of two source filters.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self {
            web: self.web || other.web,
            agent: self.agent || other.agent,
            other_device: self.other_device || other.other_device,
        }
    }
}

/// Structured representation of a user's search bar input.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ParsedQuery {
    /// Optional content kind filter (`type:image`, `t:code`, etc.).
    pub kind: Option<ContentKind>,
    /// Optional code language filter (`lang:rust`, `l:py`).
    pub lang: Option<CodeLanguage>,
    /// Optional source app substring filter (`app:arc`, `from:safari`).
    pub app: Option<String>,
    /// Optional filter on the site a clip was copied from (`site:github.com`), as
    /// [`site_filter`](crate::page::site_filter) returns it. Matches from the start of any part of
    /// the name, so `github` finds `gist.github.com`.
    pub site: Option<String>,
    /// Optional origin device substring filter (`device:mac`, `on:linux`).
    pub device: Option<String>,
    /// Restrict results to Saved / Starred items (`is:saved`, `saved:true`).
    pub saved_only: bool,
    /// Restrict results to human-authored (non-agent) clips (`from:me`, `is:me`).
    pub human_only: bool,
    /// Restrict results to clips authored by an agent (`from:agent`, `is:agent`).
    pub agent_only: bool,
    /// Restrict results to clips copied from a web page (`has:page`, `is:web`).
    pub has_page: bool,
    /// Restrict results to clips whose full content lives on another device (`is:away`, `is:remote`).
    pub away_only: bool,
    /// Union (OR) source-origin filter. Empty means no source restriction.
    pub sources: SourceFilter,
    /// Only clips last used at or after this Unix time in milliseconds (`after:monday` includes
    /// Monday; relative durations such as `after:1h` or `after:7d` subtract from `now_ms`).
    pub after_ms: Option<u64>,
    /// Only clips last used before this Unix time in milliseconds (`before:monday` leaves Monday
    /// out; relative durations subtract from `now_ms`).
    pub before_ms: Option<u64>,
    /// Agent default window: include clips at or after this Unix time in milliseconds OR any saved
    /// clip (`is_saved = 1`), regardless of age.
    pub recent_or_saved_after_ms: Option<u64>,
    /// Positive free-text terms and quoted phrases.
    pub terms: Vec<QueryTerm>,
    /// Negated terms (`-draft`).
    pub excluded_terms: Vec<String>,
    /// Inline filter chips parsed from the raw search string.
    pub chips: Vec<QueryChip>,
}

/// Single positive search term or exact quoted phrase.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueryTerm {
    /// Prefix/token term matched against FTS5.
    Token(String),
    /// Exact contiguous phrase (`"foo bar"`).
    Phrase(String),
}

/// Where a person is in time: what `today`, `monday` and a bare date mean to them.
pub struct LocalTime<'a> {
    /// Current Unix time in milliseconds.
    pub now_ms: u64,
    /// Seconds east of UTC at a given Unix time in seconds. A function, because the offset last
    /// July is often not the offset today.
    pub utc_offset_at: &'a dyn Fn(i64) -> i64,
}

impl std::fmt::Debug for LocalTime<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalTime")
            .field("now_ms", &self.now_ms)
            .finish_non_exhaustive()
    }
}

impl LocalTime<'_> {
    /// Unix timestamp in milliseconds for `word`: either a relative duration (`15m`, `1h`, `6h`,
    /// `24h`, `7d`, `30d`, `week`, `month`) subtracted from `now_ms`, or the first millisecond of a
    /// named local day (`today`, `yesterday`, weekday, `YYYY-MM-DD`).
    fn bound_ms(&self, word: &str) -> Option<u64> {
        if let Some(duration_ms) = parse_relative_duration_ms(word) {
            return Some(self.now_ms.saturating_sub(duration_ms));
        }
        self.day_start_ms(word)
    }

    /// First millisecond of the day named by `word`: an ISO date, `today`, `yesterday`, or a
    /// weekday, which means its most recent occurrence and may be today.
    fn day_start_ms(&self, word: &str) -> Option<u64> {
        let now_s = i64::try_from(self.now_ms / 1000).ok()?;
        let today = (now_s + (self.utc_offset_at)(now_s)).div_euclid(SECS_PER_DAY);
        let word = word.to_ascii_lowercase();
        let day = match word.as_str() {
            "today" => today,
            "yesterday" => today - 1,
            _ => {
                if let Some(weekday) = weekday_index(&word) {
                    // 1 January 1970 was a Thursday, so Monday is day 4 of the cycle.
                    today - (today - 4 - weekday).rem_euclid(7)
                } else {
                    parse_iso_day(&word)?
                }
            }
        };
        // Clocks may change that day, so take the offset at a first guess, then at the answer.
        let midnight = day * SECS_PER_DAY;
        let guess = midnight - (self.utc_offset_at)(midnight);
        let start = midnight - (self.utc_offset_at)(guess);
        u64::try_from(start).ok()?.checked_mul(1000)
    }
}

const SECS_PER_DAY: i64 = 86_400;

fn parse_relative_duration_ms(word: &str) -> Option<u64> {
    let lower = word.to_ascii_lowercase();
    let secs = match lower.as_str() {
        "week" => 7 * 86_400u64,
        "month" => 30 * 86_400u64,
        _ => {
            let (digits, unit) = lower.split_at(lower.len().checked_sub(1)?);
            let value: u64 = digits.parse().ok()?;
            if value == 0 {
                return None;
            }
            let unit_secs = match unit {
                "m" => 60u64,
                "h" => 3_600u64,
                "d" => 86_400u64,
                "w" => 7 * 86_400u64,
                _ => return None,
            };
            value.checked_mul(unit_secs)?
        }
    };
    secs.checked_mul(1_000)
}

fn weekday_index(word: &str) -> Option<i64> {
    let names = [
        "monday",
        "tuesday",
        "wednesday",
        "thursday",
        "friday",
        "saturday",
        "sunday",
    ];
    let idx = names
        .iter()
        .position(|name| *name == word || name.get(..3) == Some(word))?;
    i64::try_from(idx).ok()
}

/// Days since 1 January 1970 for a valid `YYYY-MM-DD`.
fn parse_iso_day(word: &str) -> Option<i64> {
    let mut parts = word.split('-');
    let (y, m, d) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || y.len() != 4 || m.len() != 2 || d.len() != 2 {
        return None;
    }
    let (y, m, d): (i64, i64, i64) = (y.parse().ok()?, m.parse().ok()?, d.parse().ok()?);
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let month_days = match m {
        2 => 28 + i64::from(leap),
        4 | 6 | 9 | 11 => 30,
        1..=12 => 31,
        _ => return None,
    };
    if !(1..=month_days).contains(&d) {
        return None;
    }
    // Howard Hinnant's days_from_civil: count years from March, so the leap day comes last.
    let y = if m <= 2 { y - 1 } else { y };
    let year_of_era = y.rem_euclid(400);
    let day_of_year = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    Some(y.div_euclid(400) * 146_097 + day_of_era - 719_468)
}

impl ParsedQuery {
    /// Parses a search string that cannot contain dates. `after:` and `before:` are plain words
    /// here, because their meaning depends on where the person is: use [`Self::parse_local`].
    #[must_use]
    pub fn parse(input: &str) -> Self {
        Self::parse_with(input, None)
    }

    /// Parses a raw user search string into filters and FTS5-safe terms.
    #[must_use]
    pub fn parse_local(input: &str, local: &LocalTime<'_>) -> Self {
        Self::parse_with(input, Some(local))
    }

    fn parse_with(input: &str, local: Option<&LocalTime<'_>>) -> Self {
        let mut out = Self::default();
        for raw_token in split_query_tokens(input) {
            if raw_token.quoted {
                let trimmed = raw_token.text.trim();
                if !trimmed.is_empty() {
                    out.terms.push(QueryTerm::Phrase(trimmed.to_owned()));
                }
                continue;
            }
            let tok = raw_token.text.trim();
            if tok.is_empty() {
                continue;
            }
            if let Some(rest) = strip_prefix_ci(tok, "type:")
                .or_else(|| strip_prefix_ci(tok, "t:"))
                .or_else(|| strip_prefix_ci(tok, "kind:"))
                && let Ok(kind) = ContentKind::from_str(rest)
            {
                out.kind = Some(kind);
                out.push_chip(QueryChip {
                    prefix: "type",
                    value: kind.as_str().to_owned(),
                    raw_token: tok.to_owned(),
                    label: kind_chip_label(kind).to_owned(),
                });
                continue;
            }
            if let Some(rest) = strip_prefix_ci(tok, "lang:").or_else(|| strip_prefix_ci(tok, "l:"))
                && let Ok(lang) = CodeLanguage::from_str(rest)
            {
                out.lang = Some(lang);
                out.push_chip(QueryChip {
                    prefix: "lang",
                    value: lang.as_str().to_owned(),
                    raw_token: tok.to_owned(),
                    label: lang.label().to_owned(),
                });
                continue;
            }
            if tok.eq_ignore_ascii_case("from:me") || tok.eq_ignore_ascii_case("is:me") {
                out.human_only = true;
                out.push_flag_chip(QueryChip {
                    prefix: "from",
                    value: "me".to_owned(),
                    raw_token: tok.to_owned(),
                    label: "Me".to_owned(),
                });
                continue;
            }
            if tok.eq_ignore_ascii_case("from:agent") || tok.eq_ignore_ascii_case("is:agent") {
                out.agent_only = true;
                out.push_flag_chip(QueryChip {
                    prefix: "from",
                    value: "agent".to_owned(),
                    raw_token: tok.to_owned(),
                    label: "Agent".to_owned(),
                });
                continue;
            }
            if tok.eq_ignore_ascii_case("from:other") || tok.eq_ignore_ascii_case("is:other") {
                out.sources.other_device = true;
                out.push_flag_chip(QueryChip {
                    prefix: "is",
                    value: "other".to_owned(),
                    raw_token: tok.to_owned(),
                    label: "Other device".to_owned(),
                });
                continue;
            }
            if let Some(rest) = strip_prefix_ci(tok, "app:")
                .or_else(|| strip_prefix_ci(tok, "from:"))
                .map(strip_wrapping_quotes)
                && !rest.is_empty()
            {
                let value = rest.to_ascii_lowercase();
                out.app = Some(value.clone());
                out.push_chip(QueryChip {
                    prefix: "app",
                    value: value.clone(),
                    raw_token: tok.to_owned(),
                    label: format!("app:{value}"),
                });
                continue;
            }
            if let Some(site) = strip_prefix_ci(tok, "site:").map(site_filter)
                && !site.is_empty()
            {
                out.site = Some(site.clone());
                out.push_chip(QueryChip {
                    prefix: "site",
                    value: site.clone(),
                    raw_token: tok.to_owned(),
                    label: format!("site:{site}"),
                });
                continue;
            }
            if let Some(rest) = strip_prefix_ci(tok, "device:")
                .or_else(|| strip_prefix_ci(tok, "on:"))
                .map(strip_wrapping_quotes)
                && !rest.is_empty()
            {
                let value = rest.to_ascii_lowercase();
                out.device = Some(value.clone());
                out.push_chip(QueryChip {
                    prefix: "device",
                    value: value.clone(),
                    raw_token: tok.to_owned(),
                    label: format!("device:{value}"),
                });
                continue;
            }
            if tok.eq_ignore_ascii_case("is:saved")
                || tok.eq_ignore_ascii_case("is:starred")
                || tok.eq_ignore_ascii_case("is:pinned")
                || tok.eq_ignore_ascii_case("saved:true")
            {
                out.saved_only = true;
                out.push_flag_chip(QueryChip {
                    prefix: "is",
                    value: "saved".to_owned(),
                    raw_token: tok.to_owned(),
                    label: "Saved".to_owned(),
                });
                continue;
            }
            if tok.eq_ignore_ascii_case("has:page") || tok.eq_ignore_ascii_case("is:web") {
                out.has_page = true;
                out.push_flag_chip(QueryChip {
                    prefix: "has",
                    value: "page".to_owned(),
                    raw_token: tok.to_owned(),
                    label: "From web".to_owned(),
                });
                continue;
            }
            if tok.eq_ignore_ascii_case("is:away") || tok.eq_ignore_ascii_case("is:remote") {
                out.away_only = true;
                out.push_flag_chip(QueryChip {
                    prefix: "is",
                    value: "away".to_owned(),
                    raw_token: tok.to_owned(),
                    label: "Away".to_owned(),
                });
                continue;
            }
            if let Some(local) = local {
                if let Some(rest) = strip_prefix_ci(tok, "after:")
                    && let Some(ms) = local.bound_ms(rest)
                {
                    let value = rest.to_ascii_lowercase();
                    out.after_ms = Some(ms);
                    out.push_chip(QueryChip {
                        prefix: "after",
                        value: value.clone(),
                        raw_token: tok.to_owned(),
                        label: format!("after:{value}"),
                    });
                    continue;
                }
                if let Some(rest) = strip_prefix_ci(tok, "before:")
                    && let Some(ms) = local.bound_ms(rest)
                {
                    let value = rest.to_ascii_lowercase();
                    out.before_ms = Some(ms);
                    out.push_chip(QueryChip {
                        prefix: "before",
                        value: value.clone(),
                        raw_token: tok.to_owned(),
                        label: format!("before:{value}"),
                    });
                    continue;
                }
            }
            if let Some(neg) = tok.strip_prefix('-') {
                // A lone dash is someone about to type the word to leave out.
                if !neg.is_empty() {
                    out.excluded_terms.push(neg.to_owned());
                }
                continue;
            }
            out.terms.push(QueryTerm::Token(tok.to_owned()));
        }
        out
    }

    /// Compiles the terms a clip must contain into a safe SQLite FTS5 `MATCH` expression, or
    /// `None` when the query has no words to look for.
    ///
    /// Every word matches as a prefix. Everything is quoted, so punctuation (`C++`, `foo-bar`,
    /// `https://`, `a:b`) never triggers an FTS5 syntax error.
    #[must_use]
    pub fn to_fts5_match(&self) -> Option<String> {
        if self.terms.is_empty() {
            return None;
        }
        let mut out = String::new();
        for term in &self.terms {
            match term {
                QueryTerm::Phrase(phrase) => {
                    let mut words = split_fts_words(phrase);
                    if let Some(first) = words.next() {
                        if !out.is_empty() {
                            out.push_str(" AND ");
                        }
                        out.push('"');
                        out.push_str(first);
                        for w in words {
                            out.push(' ');
                            out.push_str(w);
                        }
                        out.push('"');
                    }
                }
                QueryTerm::Token(token) => {
                    for word in split_fts_words(token) {
                        if !out.is_empty() {
                            out.push_str(" AND ");
                        }
                        out.push('"');
                        out.push_str(word);
                        out.push_str("\"*");
                    }
                }
            }
        }
        (!out.is_empty()).then_some(out)
    }

    /// Compiles the terms a clip must not contain, joined by `OR`.
    #[must_use]
    pub fn excluded_fts5_match(&self) -> Option<String> {
        if self.excluded_terms.is_empty() {
            return None;
        }
        let mut out = String::new();
        for term in &self.excluded_terms {
            let mut words = split_fts_words(term);
            if let Some(first) = words.next() {
                if !out.is_empty() {
                    out.push_str(" OR ");
                }
                out.push('"');
                out.push_str(first);
                for w in words {
                    out.push(' ');
                    out.push_str(w);
                }
                out.push('"');
            }
        }
        (!out.is_empty()).then_some(out)
    }

    /// `true` when something was typed that no index can match, such as `++`. The honest answer is
    /// no results rather than everything.
    #[must_use]
    pub fn is_unsearchable(&self) -> bool {
        !self.terms.is_empty()
            && !self.terms.iter().any(|term| {
                let raw = match term {
                    QueryTerm::Token(s) | QueryTerm::Phrase(s) => s.as_str(),
                };
                split_fts_words(raw).next().is_some()
            })
    }

    /// Deduplicated, lowercased positive tokens and phrases for UI substring highlighting.
    #[must_use]
    pub fn highlight_terms(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(self.terms.len());
        for term in &self.terms {
            let raw = match term {
                QueryTerm::Token(s) | QueryTerm::Phrase(s) => s.trim(),
            };
            if raw.is_empty() {
                continue;
            }
            let lower = raw.to_lowercase();
            if !out.contains(&lower) {
                out.push(lower);
            }
        }
        out
    }

    /// Inline removable filter chips corresponding to active filters in this query.
    #[must_use]
    pub fn active_chips(&self) -> Vec<QueryChip> {
        if !self.chips.is_empty() {
            return self.chips.clone();
        }
        let mut out = Vec::new();
        if let Some(kind) = self.kind {
            out.push(QueryChip {
                prefix: "type",
                value: kind.as_str().to_owned(),
                raw_token: format!("type:{}", kind.as_str()),
                label: kind_chip_label(kind).to_owned(),
            });
        }
        if let Some(lang) = self.lang {
            out.push(QueryChip {
                prefix: "lang",
                value: lang.as_str().to_owned(),
                raw_token: format!("lang:{}", lang.as_str()),
                label: lang.label().to_owned(),
            });
        }
        if let Some(app) = &self.app {
            out.push(QueryChip {
                prefix: "app",
                value: app.clone(),
                raw_token: format!("app:{app}"),
                label: format!("app:{app}"),
            });
        }
        if let Some(site) = &self.site {
            out.push(QueryChip {
                prefix: "site",
                value: site.clone(),
                raw_token: format!("site:{site}"),
                label: format!("site:{site}"),
            });
        }
        if let Some(device) = &self.device {
            out.push(QueryChip {
                prefix: "device",
                value: device.clone(),
                raw_token: format!("device:{device}"),
                label: format!("device:{device}"),
            });
        }
        if self.saved_only {
            out.push(QueryChip {
                prefix: "is",
                value: "saved".to_owned(),
                raw_token: "is:saved".to_owned(),
                label: "Saved".to_owned(),
            });
        }
        if self.human_only {
            out.push(QueryChip {
                prefix: "from",
                value: "me".to_owned(),
                raw_token: "from:me".to_owned(),
                label: "Me".to_owned(),
            });
        }
        if self.agent_only || self.sources.agent {
            out.push(QueryChip {
                prefix: "from",
                value: "agent".to_owned(),
                raw_token: "from:agent".to_owned(),
                label: "Agent".to_owned(),
            });
        }
        if self.has_page || self.sources.web {
            out.push(QueryChip {
                prefix: "has",
                value: "page".to_owned(),
                raw_token: "has:page".to_owned(),
                label: "From web".to_owned(),
            });
        }
        if self.sources.other_device {
            out.push(QueryChip {
                prefix: "is",
                value: "other".to_owned(),
                raw_token: "is:other".to_owned(),
                label: "Other device".to_owned(),
            });
        }
        if self.away_only {
            out.push(QueryChip {
                prefix: "is",
                value: "away".to_owned(),
                raw_token: "is:away".to_owned(),
                label: "Away".to_owned(),
            });
        }
        out
    }

    /// Removes the first unquoted occurrence of `raw_token` from `input` while keeping quotes and
    /// all other tokens intact.
    #[must_use]
    pub fn remove_chip(input: &str, raw_token: &str) -> String {
        let mut kept = Vec::new();
        let mut removed = false;
        let bytes = input.as_bytes();
        let mut i = 0;

        while i < bytes.len() {
            while i < input.len() {
                let ch = input[i..].chars().next().unwrap_or(' ');
                if ch.is_whitespace() {
                    i += ch.len_utf8();
                } else {
                    break;
                }
            }
            if i >= input.len() {
                break;
            }
            let start = i;
            let mut in_quotes = false;
            let mut saw_quote = false;
            while i < input.len() {
                let ch = input[i..].chars().next().unwrap_or(' ');
                if ch == '"' {
                    in_quotes = !in_quotes;
                    saw_quote = true;
                    i += 1;
                } else if ch.is_whitespace() && !in_quotes {
                    break;
                } else {
                    i += ch.len_utf8();
                }
            }
            let slice = &input[start..i];
            if !removed && (!saw_quote || !slice.starts_with('"')) && slice == raw_token {
                removed = true;
            } else {
                kept.push(slice);
            }
        }
        kept.join(" ")
    }

    fn push_chip(&mut self, chip: QueryChip) {
        if let Some(pos) = self.chips.iter().position(|c| c.prefix == chip.prefix) {
            self.chips[pos] = chip;
        } else {
            self.chips.push(chip);
        }
    }

    fn push_flag_chip(&mut self, chip: QueryChip) {
        if !self
            .chips
            .iter()
            .any(|c| c.prefix == chip.prefix && c.value == chip.value)
        {
            self.chips.push(chip);
        }
    }
}

const fn kind_chip_label(kind: ContentKind) -> &'static str {
    match kind {
        ContentKind::Text => "Text",
        ContentKind::Code => "Code",
        ContentKind::Link => "Link",
        ContentKind::Image => "Image",
        ContentKind::File => "File",
        ContentKind::Colour => "Colour",
    }
}

/// Streams ASCII and common European Latin diacritics folded to lowercase search bytes directly
/// into `out`, matching FTS5 `unicode61 remove_diacritics 2` (plus `ł`, `ø`, `æ`, `œ`, and `ß`)
/// with zero intermediate `String` allocation.
pub fn append_folded_for_search(input: &str, out: &mut Vec<u8>) {
    if input.is_ascii() {
        out.reserve(input.len());
        out.extend(input.bytes().map(|b| b.to_ascii_lowercase()));
        return;
    }
    out.reserve(input.len());
    let mut utf8 = [0u8; 4];
    for ch in input.chars() {
        if ch.is_ascii() {
            out.push((ch as u8).to_ascii_lowercase());
            continue;
        }
        if ('\u{0300}'..='\u{036f}').contains(&ch) {
            continue;
        }
        if let Some(folded) = fold_latin_char(ch) {
            out.extend_from_slice(folded.as_bytes());
        } else {
            for lower in ch.to_lowercase() {
                out.extend_from_slice(lower.encode_utf8(&mut utf8).as_bytes());
            }
        }
    }
}

/// Folds ASCII and common European Latin diacritics to lowercase search form matching FTS5
/// `unicode61 remove_diacritics 2` (plus `ł`, `ø`, `æ`, `œ`, and `ß`).
#[must_use]
pub fn fold_for_search(input: &str) -> String {
    if input.is_ascii() {
        return input.to_ascii_lowercase();
    }
    let mut bytes = Vec::with_capacity(input.len());
    append_folded_for_search(input, &mut bytes);
    String::from_utf8(bytes).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

const fn fold_latin_char(ch: char) -> Option<&'static str> {
    match ch {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' | 'À' | 'Á' | 'Â' | 'Ã' | 'Ä' | 'Å'
        | 'Ā' | 'Ă' | 'Ą' => Some("a"),
        'æ' | 'Æ' => Some("ae"),
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' | 'Ç' | 'Ć' | 'Ĉ' | 'Ċ' | 'Č' => Some("c"),
        'ď' | 'đ' | 'Ď' | 'Đ' => Some("d"),
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' | 'È' | 'É' | 'Ê' | 'Ë' | 'Ē' | 'Ĕ'
        | 'Ė' | 'Ę' | 'Ě' => Some("e"),
        'ĝ' | 'ğ' | 'ġ' | 'ģ' | 'Ĝ' | 'Ğ' | 'Ġ' | 'Ģ' => Some("g"),
        'ĥ' | 'ħ' | 'Ĥ' | 'Ħ' => Some("h"),
        'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' | 'Ì' | 'Í' | 'Î' | 'Ï' | 'Ĩ' | 'Ī'
        | 'Ĭ' | 'Į' | 'İ' => Some("i"),
        'ĵ' | 'Ĵ' => Some("j"),
        'ķ' | 'Ķ' => Some("k"),
        'ĺ' | 'ļ' | 'ľ' | 'ŀ' | 'ł' | 'Ĺ' | 'Ļ' | 'Ľ' | 'Ŀ' | 'Ł' => Some("l"),
        'ñ' | 'ń' | 'ņ' | 'ň' | 'Ñ' | 'Ń' | 'Ņ' | 'Ň' => Some("n"),
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő' | 'Ò' | 'Ó' | 'Ô' | 'Õ' | 'Ö' | 'Ø'
        | 'Ō' | 'Ŏ' | 'Ő' => Some("o"),
        'œ' | 'Œ' => Some("oe"),
        'ŕ' | 'ŗ' | 'ř' | 'Ŕ' | 'Ŗ' | 'Ř' => Some("r"),
        'ś' | 'ŝ' | 'ş' | 'š' | 'Ś' | 'Ŝ' | 'Ş' | 'Š' => Some("s"),
        'ß' | 'ẞ' => Some("ss"),
        'ţ' | 'ť' | 'ŧ' | 'Ţ' | 'Ť' | 'Ŧ' => Some("t"),
        'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' | 'Ù' | 'Ú' | 'Û' | 'Ü' | 'Ũ'
        | 'Ū' | 'Ŭ' | 'Ů' | 'Ű' | 'Ų' => Some("u"),
        'ŵ' | 'Ŵ' => Some("w"),
        'ý' | 'ÿ' | 'ŷ' | 'Ý' | 'Ÿ' | 'Ŷ' => Some("y"),
        'ź' | 'ż' | 'ž' | 'Ź' | 'Ż' | 'Ž' => Some("z"),
        _ => None,
    }
}

struct RawToken {
    text: String,
    quoted: bool,
}

fn split_query_tokens(input: &str) -> Vec<RawToken> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut in_filter_quotes = false;

    for ch in input.chars() {
        if ch == '"' {
            if in_filter_quotes {
                current.push('"');
                tokens.push(RawToken {
                    text: std::mem::take(&mut current),
                    quoted: false,
                });
                in_filter_quotes = false;
            } else if in_quotes {
                tokens.push(RawToken {
                    text: std::mem::take(&mut current),
                    quoted: true,
                });
                in_quotes = false;
            } else if is_quoted_filter_prefix(&current) {
                current.push('"');
                in_filter_quotes = true;
            } else {
                if !current.is_empty() {
                    tokens.push(RawToken {
                        text: std::mem::take(&mut current),
                        quoted: false,
                    });
                }
                in_quotes = true;
            }
        } else if ch.is_whitespace() && !in_quotes && !in_filter_quotes {
            if !current.is_empty() {
                tokens.push(RawToken {
                    text: std::mem::take(&mut current),
                    quoted: false,
                });
            }
        } else {
            current.push(ch);
        }
    }
    if !current.is_empty() {
        tokens.push(RawToken {
            text: current,
            quoted: in_quotes,
        });
    }
    tokens
}

fn is_quoted_filter_prefix(s: &str) -> bool {
    s.eq_ignore_ascii_case("app:")
        || s.eq_ignore_ascii_case("from:")
        || s.eq_ignore_ascii_case("device:")
        || s.eq_ignore_ascii_case("on:")
}

fn strip_wrapping_quotes(s: &str) -> &str {
    if let Some(inner) = s.strip_prefix('"') {
        inner.strip_suffix('"').unwrap_or(inner).trim()
    } else {
        s
    }
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix) {
        s.get(prefix.len()..)
    } else {
        None
    }
}

/// Splits text into the runs FTS5 would index. `_` stays inside a run, which FTS5 then reads as
/// words that must follow each other. Combining accents stay too: macOS file names spell `é` as two
/// characters and FTS5 folds them into one letter.
fn split_fts_words(s: &str) -> impl Iterator<Item = &str> {
    s.split(|c: char| !c.is_alphanumeric() && c != '_' && !('\u{300}'..='\u{36f}').contains(&c))
        .filter(|part| part.chars().any(char::is_alphanumeric))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_inline_filters_phrases_and_exclusions() {
        let q = ParsedQuery::parse(
            r#"type:code app:Zed Site:www.GitHub.com is:saved "fn main" rust -draft"#,
        );
        assert_eq!(q.kind, Some(ContentKind::Code));
        assert_eq!(q.app.as_deref(), Some("zed"));
        assert_eq!(q.site.as_deref(), Some("github.com"));
        assert!(q.saved_only);
        assert_eq!(
            q.terms,
            vec![
                QueryTerm::Phrase("fn main".into()),
                QueryTerm::Token("rust".into()),
            ]
        );
        assert_eq!(q.excluded_terms, vec!["draft".to_owned()]);
        assert_eq!(
            q.to_fts5_match().as_deref(),
            Some("\"fn main\" AND \"rust\"*")
        );
        assert_eq!(q.excluded_fts5_match().as_deref(), Some("\"draft\""));
    }

    #[test]
    fn compiles_punctuation_heavy_queries_safely() {
        let q = ParsedQuery::parse("https://fairly-certain.dev/foo-bar C++");
        assert_eq!(
            q.to_fts5_match().as_deref(),
            Some(
                "\"https\"* AND \"fairly\"* AND \"certain\"* AND \"dev\"* AND \"foo\"* AND \"bar\"* AND \"C\"*"
            )
        );
        assert!(ParsedQuery::parse("++").is_unsearchable());
        assert!(!ParsedQuery::parse("-").is_unsearchable());
    }

    #[test]
    fn colour_american_and_british_spelling_both_parse() {
        assert_eq!(
            ParsedQuery::parse("type:color").kind,
            Some(ContentKind::Colour)
        );
        assert_eq!(
            ParsedQuery::parse("type:colour").kind,
            Some(ContentKind::Colour)
        );
    }

    #[test]
    fn dates_follow_the_callers_clock_and_time_zone() {
        // Ireland in 2026: UTC+1 from 29 March 01:00 UTC to 25 October 01:00 UTC.
        let dublin = |s: i64| {
            if (1_774_746_000..1_792_890_000).contains(&s) {
                3600
            } else {
                0
            }
        };
        // Thursday 24 December 2026, 19:30.
        let at = |now_s: u64, q: &str| {
            let local = LocalTime {
                now_ms: now_s * 1000,
                utc_offset_at: &dublin,
            };
            let q = ParsedQuery::parse_local(q, &local);
            (q.after_ms.map(|v| v / 1000), q.before_ms.map(|v| v / 1000))
        };
        let xmas_eve = 1_798_070_400;
        let now = xmas_eve + 19 * 3600 + 1800;
        assert_eq!(at(now, "after:today").0, Some(xmas_eve));
        assert_eq!(at(now, "after:yesterday").0, Some(xmas_eve - 86_400));
        assert_eq!(at(now, "after:thursday").0, Some(xmas_eve));
        assert_eq!(
            at(now, "AFTER:Mon before:wed"),
            (Some(xmas_eve - 3 * 86_400), Some(xmas_eve - 86_400))
        );
        assert_eq!(at(now, "after:friday").0, Some(xmas_eve - 6 * 86_400));
        // Summer midnight in Dublin is 23:00 UTC, and on the change days the old offset still holds.
        assert_eq!(at(now, "after:2026-07-01").0, Some(1_782_864_000 - 3600));
        assert_eq!(at(now, "before:2026-03-29").1, Some(1_774_742_400));
        assert_eq!(at(now, "before:2026-10-25").1, Some(1_792_886_400 - 3600));
        // Just after a summer midnight it is already the next day, whatever UTC says.
        assert_eq!(
            at(1_782_864_000 - 1800, "after:today").0,
            Some(1_782_864_000 - 3600)
        );
        // Not a date, so it stays a search word.
        assert_eq!(at(now, "after:2026-02-29"), (None, None));
        assert!(!ParsedQuery::parse("after:2026-02-29").terms.is_empty());
    }

    #[test]
    fn parses_new_filters_and_relative_durations() {
        let local = LocalTime {
            now_ms: 1_800_000_000_000,
            utc_offset_at: &|_| 0,
        };
        let q = ParsedQuery::parse_local(
            "l:py on:Linux from:agent has:page is:away after:7d before:15m",
            &local,
        );
        assert_eq!(q.lang, Some(CodeLanguage::Python));
        assert_eq!(q.device.as_deref(), Some("linux"));
        assert_eq!(q.app, None);
        assert!(q.agent_only);
        assert!(q.has_page);
        assert!(q.away_only);
        assert_eq!(q.after_ms, Some(1_800_000_000_000 - 7 * 86_400_000));
        assert_eq!(q.before_ms, Some(1_800_000_000_000 - 15 * 60_000));

        assert_eq!(
            ParsedQuery::parse_local("after:1h", &local).after_ms,
            Some(1_800_000_000_000 - 3_600_000)
        );
        assert_eq!(
            ParsedQuery::parse_local("after:6h", &local).after_ms,
            Some(1_800_000_000_000 - 6 * 3_600_000)
        );
        assert_eq!(
            ParsedQuery::parse_local("after:24h", &local).after_ms,
            Some(1_800_000_000_000 - 24 * 3_600_000)
        );
        assert_eq!(
            ParsedQuery::parse_local("after:30d", &local).after_ms,
            Some(1_800_000_000_000 - 30 * 86_400_000)
        );
        assert_eq!(
            ParsedQuery::parse_local("after:week", &local).after_ms,
            Some(1_800_000_000_000 - 7 * 86_400_000)
        );
        assert_eq!(
            ParsedQuery::parse_local("after:month", &local).after_ms,
            Some(1_800_000_000_000 - 30 * 86_400_000)
        );
        assert_eq!(ParsedQuery::parse_local("after:0d", &local).after_ms, None);
        assert!(ParsedQuery::parse("is:agent is:web is:remote").agent_only);
        assert!(ParsedQuery::parse("is:agent is:web is:remote").has_page);
        assert!(ParsedQuery::parse("is:agent is:web is:remote").away_only);
        assert_eq!(ParsedQuery::parse("lang:rs").lang, Some(CodeLanguage::Rust));
        assert_eq!(
            ParsedQuery::parse("device:mac").device.as_deref(),
            Some("mac")
        );
    }

    #[test]
    fn source_filter_helpers_and_inline_tokens() {
        let empty = SourceFilter::default();
        assert!(empty.is_empty());
        assert!(!empty.any());

        let web = SourceFilter {
            web: true,
            ..Default::default()
        };
        let agent = SourceFilter {
            agent: true,
            ..Default::default()
        };
        let other = SourceFilter {
            other_device: true,
            ..Default::default()
        };
        let combined = web.union(agent).union(other);
        assert!(!combined.is_empty());
        assert!(combined.any());
        assert!(combined.web && combined.agent && combined.other_device);

        let q1 = ParsedQuery::parse("from:other");
        assert!(q1.sources.other_device);
        assert_eq!(q1.app, None);
        assert_eq!(q1.active_chips()[0].label, "Other device");

        let q2 = ParsedQuery::parse("is:other");
        assert!(q2.sources.other_device);
        assert_eq!(q2.active_chips()[0].raw_token, "is:other");

        let q3 = ParsedQuery {
            sources: combined,
            ..Default::default()
        };
        assert_eq!(q3.active_chips().len(), 3);
    }

    #[test]
    fn from_me_and_is_me_set_human_only_not_app() {
        for token in ["from:me", "is:me", "FROM:ME", "IS:ME"] {
            let q = ParsedQuery::parse(token);
            assert!(q.human_only, "{token}");
            assert!(!q.agent_only, "{token}");
            assert_eq!(q.app, None, "{token}");
            let chips = q.active_chips();
            assert_eq!(chips.len(), 1, "{token}");
            assert_eq!(chips[0].prefix, "from", "{token}");
            assert_eq!(chips[0].value, "me", "{token}");
            assert_eq!(chips[0].label, "Me", "{token}");
        }
        let q = ParsedQuery::parse("from:me is:other");
        assert!(q.human_only);
        assert!(q.sources.other_device);
        assert_eq!(q.app, None);

        let fallback = ParsedQuery {
            human_only: true,
            ..Default::default()
        };
        assert_eq!(fallback.active_chips()[0].raw_token, "from:me");
    }

    #[test]
    fn parses_quoted_app_from_and_device_values_with_spaces() {
        let q = ParsedQuery::parse(r#"app:"Brave Browser" "exact phrase" rust"#);
        assert_eq!(q.app.as_deref(), Some("brave browser"));
        assert_eq!(
            q.terms,
            vec![
                QueryTerm::Phrase("exact phrase".into()),
                QueryTerm::Token("rust".into()),
            ]
        );
        assert_eq!(q.active_chips()[0].raw_token, r#"app:"Brave Browser""#);
        assert_eq!(q.active_chips()[0].label, "app:brave browser");
        assert_eq!(
            ParsedQuery::remove_chip(
                r#"app:"Brave Browser" "exact phrase" rust"#,
                r#"app:"Brave Browser""#
            ),
            r#""exact phrase" rust"#
        );

        let q_from = ParsedQuery::parse(r#"from:"T3 Code" device:"MacBook Pro""#);
        assert_eq!(q_from.app.as_deref(), Some("t3 code"));
        assert_eq!(q_from.device.as_deref(), Some("macbook pro"));

        let q_on = ParsedQuery::parse(r#"on:"Linux Box""#);
        assert_eq!(q_on.device.as_deref(), Some("linux box"));

        // Unclosed quote while typing still parses cleanly.
        let q_partial = ParsedQuery::parse(r#"app:"Brave Browser"#);
        assert_eq!(q_partial.app.as_deref(), Some("brave browser"));

        // Empty quoted value does not set a filter.
        let q_empty = ParsedQuery::parse(r#"app:"""#);
        assert_eq!(q_empty.app, None);
    }

    #[test]
    fn chips_highlight_terms_and_remove_chip() {
        let local = LocalTime {
            now_ms: 1_800_000_000_000,
            utc_offset_at: &|_| 0,
        };
        let raw = r#"type:code l:py "fn main" rust RUST after:7d is:saved"#;
        let q = ParsedQuery::parse_local(raw, &local);
        assert_eq!(q.highlight_terms(), vec!["fn main", "rust"]);

        let chips = q.active_chips();
        assert_eq!(chips.len(), 4);
        assert_eq!(chips[0].prefix, "type");
        assert_eq!(chips[0].raw_token, "type:code");
        assert_eq!(chips[0].label, "Code");
        assert_eq!(chips[1].prefix, "lang");
        assert_eq!(chips[1].value, "python");
        assert_eq!(chips[1].raw_token, "l:py");
        assert_eq!(chips[2].prefix, "after");
        assert_eq!(chips[2].label, "after:7d");
        assert_eq!(chips[3].prefix, "is");
        assert_eq!(chips[3].label, "Saved");

        assert_eq!(
            ParsedQuery::remove_chip(raw, "l:py"),
            r#"type:code "fn main" rust RUST after:7d is:saved"#
        );
        assert_eq!(
            ParsedQuery::remove_chip(r#"type:code "type:code" rust"#, "type:code"),
            r#""type:code" rust"#
        );
        assert_eq!(ParsedQuery::remove_chip("lang:rust", "lang:rust"), "");
    }

    #[test]
    fn folds_ascii_irish_polish_and_european_diacritics() {
        assert_eq!(fold_for_search("Hello World 123"), "hello world 123");
        assert_eq!(
            fold_for_search("Fáilte Éireann Ór Úll Íosa"),
            "failte eireann or ull iosa"
        );
        assert_eq!(
            fold_for_search("Zażółć gęślą jaźń ŁÓDŹ"),
            "zazolc gesla jazn lodz"
        );
        assert_eq!(
            fold_for_search("Übergrößer Façade Niño"),
            "ubergrosser facade nino"
        );
        // NFD decomposed combining accent (as macOS file names use).
        assert_eq!(fold_for_search("cafe\u{0301}"), "cafe");
    }
}
