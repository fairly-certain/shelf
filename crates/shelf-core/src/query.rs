//! Fast search query parser supporting inline filters (`type:`, `app:`, `is:saved`, `-term`,
//! `"quoted phrases"`) and safe SQLite FTS5 `MATCH` compilation.

use std::str::FromStr;

use shelf_protocol::ContentKind;

/// Structured representation of a user's search bar input.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ParsedQuery {
    /// Optional content kind filter (`type:image`, `t:code`, etc.).
    pub kind: Option<ContentKind>,
    /// Optional source app substring filter (`app:arc`, `from:safari`).
    pub app: Option<String>,
    /// Restrict results to Saved / Starred items (`is:saved`, `saved:true`).
    pub saved_only: bool,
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

impl ParsedQuery {
    /// Parses a raw user search string into filters and FTS5-safe terms.
    #[must_use]
    pub fn parse(input: &str) -> Self {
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
            if tok.eq_ignore_ascii_case("is:saved")
                || tok.eq_ignore_ascii_case("is:starred")
                || tok.eq_ignore_ascii_case("is:pinned")
                || tok.eq_ignore_ascii_case("saved:true")
            {
                out.saved_only = true;
                continue;
            }
            if let Some(neg) = tok.strip_prefix('-')
                && !neg.is_empty()
            {
                out.excluded_terms.push(neg.to_owned());
                continue;
            }
            out.terms.push(QueryTerm::Token(tok.to_owned()));
        }
        out
    }

    /// Returns `true` when there are no free-text or excluded FTS5 terms (filter-only scan).
    #[must_use]
    pub fn has_text_terms(&self) -> bool {
        !self.terms.is_empty()
    }

    /// Compiles positive and excluded terms into a safe SQLite FTS5 `MATCH` expression.
    ///
    /// Every token is quoted and internal double quotes are escaped so arbitrary punctuation
    /// (`C++`, `foo-bar`, `https://`, `a:b`) never triggers an FTS5 syntax error.
    #[must_use]
    pub fn to_fts5_match(&self) -> Option<String> {
        if self.terms.is_empty() {
            return None;
        }
        let mut parts = Vec::with_capacity(self.terms.len() + self.excluded_terms.len());
        for term in &self.terms {
            match term {
                QueryTerm::Phrase(phrase) => {
                    let cleaned = sanitize_fts_phrase(phrase);
                    if !cleaned.is_empty() {
                        parts.push(format!("\"{cleaned}\""));
                    }
                }
                QueryTerm::Token(token) => {
                    // Split punctuation-heavy tokens (like URLs or snake_case) into sub-tokens
                    // with prefix matching on the last sub-token so partial typing matches fast.
                    let sub_tokens = split_fts_words(token);
                    if sub_tokens.is_empty() {
                        continue;
                    }
                    let last_idx = sub_tokens.len() - 1;
                    for (idx, word) in sub_tokens.into_iter().enumerate() {
                        let escaped = word.replace('"', "\"\"");
                        if idx == last_idx && escaped.chars().count() >= 2 {
                            parts.push(format!("\"{escaped}\"*"));
                        } else {
                            parts.push(format!("\"{escaped}\""));
                        }
                    }
                }
            }
        }
        if parts.is_empty() {
            return None;
        }
        let mut expr = parts.join(" AND ");
        for neg in &self.excluded_terms {
            for word in split_fts_words(neg) {
                let escaped = word.replace('"', "\"\"");
                expr.push_str(&format!(" NOT \"{escaped}\""));
            }
        }
        Some(expr)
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

fn split_fts_words(s: &str) -> Vec<&str> {
    s.split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|part| !part.is_empty())
        .collect()
}

fn sanitize_fts_phrase(phrase: &str) -> String {
    split_fts_words(phrase).join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_inline_filters_phrases_and_exclusions() {
        let q = ParsedQuery::parse(r#"type:code app:Zed is:saved "fn main" rust -draft"#);
        assert_eq!(q.kind, Some(ContentKind::Code));
        assert_eq!(q.app.as_deref(), Some("zed"));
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
            Some("\"fn main\" AND \"rust\"* NOT \"draft\"")
        );
    }

    #[test]
    fn compiles_punctuation_heavy_queries_safely() {
        let q = ParsedQuery::parse("https://fairly-certain.dev/foo-bar C++");
        assert_eq!(
            q.to_fts5_match().as_deref(),
            Some(
                "\"https\" AND \"fairly\" AND \"certain\" AND \"dev\" AND \"foo\" AND \"bar\"* AND \"C\""
            )
        );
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
}
