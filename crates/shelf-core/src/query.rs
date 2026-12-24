//! Fast search query parser supporting inline filters (`type:`, `app:`, `site:`, `is:saved`,
//! `after:`, `before:`, `-term`, `"quoted phrases"`) and safe SQLite FTS5 `MATCH` compilation.

use std::str::FromStr;

use shelf_protocol::ContentKind;

use crate::page::site_filter;

/// Structured representation of a user's search bar input.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ParsedQuery {
    /// Optional content kind filter (`type:image`, `t:code`, etc.).
    pub kind: Option<ContentKind>,
    /// Optional source app substring filter (`app:arc`, `from:safari`).
    pub app: Option<String>,
    /// Optional filter on the site a clip was copied from (`site:github.com`), as
    /// [`site_filter`](crate::page::site_filter) returns it. Matches from the start of any part of
    /// the name, so `github` finds `gist.github.com`.
    pub site: Option<String>,
    /// Restrict results to Saved / Starred items (`is:saved`, `saved:true`).
    pub saved_only: bool,
    /// Only clips last used at or after this Unix time in milliseconds (`after:monday` includes
    /// Monday).
    pub after_ms: Option<u64>,
    /// Only clips last used before this Unix time in milliseconds (`before:monday` leaves Monday
    /// out).
    pub before_ms: Option<u64>,
    /// Positive free-text terms and quoted phrases.
    pub terms: Vec<QueryTerm>,
    /// Negated terms (`-draft`).
    pub excluded_terms: Vec<String>,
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
                continue;
            }
            if let Some(rest) =
                strip_prefix_ci(tok, "app:").or_else(|| strip_prefix_ci(tok, "from:"))
                && !rest.is_empty()
            {
                out.app = Some(rest.to_ascii_lowercase());
                continue;
            }
            if let Some(site) = strip_prefix_ci(tok, "site:").map(site_filter)
                && !site.is_empty()
            {
                out.site = Some(site);
                continue;
            }
            if tok.eq_ignore_ascii_case("is:saved")
                || tok.eq_ignore_ascii_case("is:starred")
                || tok.eq_ignore_ascii_case("is:pinned")
                || tok.eq_ignore_ascii_case("saved:true")
            {
                out.saved_only = true;
                continue;
            }
            if let Some(local) = local {
                if let Some(rest) = strip_prefix_ci(tok, "after:")
                    && let Some(ms) = local.day_start_ms(rest)
                {
                    out.after_ms = Some(ms);
                    continue;
                }
                if let Some(rest) = strip_prefix_ci(tok, "before:")
                    && let Some(ms) = local.day_start_ms(rest)
                {
                    out.before_ms = Some(ms);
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
        let mut parts = Vec::with_capacity(self.terms.len());
        for term in &self.terms {
            match term {
                QueryTerm::Phrase(phrase) => parts.extend(quote_phrase(phrase)),
                QueryTerm::Token(token) => {
                    parts.extend(split_fts_words(token).map(|word| format!("\"{word}\"*")));
                }
            }
        }
        (!parts.is_empty()).then(|| parts.join(" AND "))
    }

    /// Compiles the terms a clip must not contain, joined by `OR`.
    #[must_use]
    pub fn excluded_fts5_match(&self) -> Option<String> {
        let parts: Vec<String> = self
            .excluded_terms
            .iter()
            .filter_map(|term| quote_phrase(term))
            .collect();
        (!parts.is_empty()).then(|| parts.join(" OR "))
    }

    /// `true` when something was typed that no index can match, such as `++`. The honest answer is
    /// no results rather than everything.
    #[must_use]
    pub fn is_unsearchable(&self) -> bool {
        !self.terms.is_empty() && self.to_fts5_match().is_none()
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

    for ch in input.chars() {
        if ch == '"' {
            if in_quotes {
                tokens.push(RawToken {
                    text: std::mem::take(&mut current),
                    quoted: true,
                });
                in_quotes = false;
            } else {
                if !current.is_empty() {
                    tokens.push(RawToken {
                        text: std::mem::take(&mut current),
                        quoted: false,
                    });
                }
                in_quotes = true;
            }
        } else if ch.is_whitespace() && !in_quotes {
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

fn quote_phrase(phrase: &str) -> Option<String> {
    let words: Vec<&str> = split_fts_words(phrase).collect();
    (!words.is_empty()).then(|| format!("\"{}\"", words.join(" ")))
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
}
