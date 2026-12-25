//! CLI-only F5 commands: `shelf back` (resolve a clip or snippet back to its source URL with a
//! W3C Scroll-to-Text-Fragment) and `shelf where` (show where a clip landed and where it was
//! captured from local `clip_events`).
//!
//! Neither command is exposed over MCP (which remains at exactly 5 tools).

use std::process::Command;
use std::str::FromStr;

use serde::Serialize;
use shelf_core::{Clock, WireErrorCode};
use shelf_protocol::{ClipItem, ItemId};
use shelf_store::ShelfStore;

use crate::ops::{CmdError, SHORT_ID_DIGITS};

/// Default number of events returned by `shelf where`.
pub const DEFAULT_WHERE_LIMIT: usize = 50;
/// Maximum number of events returned by `shelf where`.
pub const MAX_WHERE_LIMIT: usize = 500;
/// Minimum hex digits accepted when treating a `shelf back` target as a clip ID prefix.
const MIN_ID_DIGITS: usize = 6;
/// Maximum words extracted from clip text for a `#:~:text=` fragment directive.
const MAX_FRAGMENT_WORDS: usize = 8;

/// JSON and human result for `shelf back`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BackResult {
    pub item_id: String,
    pub short_id: String,
    pub source_url: String,
    pub fragment_url: Option<String>,
    pub openable: bool,
    pub opened: bool,
    pub source_name: Option<String>,
    pub updated_at_ms: u64,
    pub matched_by: &'static str,
}

/// One event row returned by `shelf where`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WhereEventRow {
    pub at_ms: u64,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_bundle_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// JSON and human result for `shelf where`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WhereResult {
    pub item_id: String,
    pub short_id: String,
    pub pasted_count: usize,
    pub copied_out_count: usize,
    pub copy_count: usize,
    pub events: Vec<WhereEventRow>,
}

/// Extracts a lowercased RFC 3986 URI scheme if present and syntactically valid.
#[must_use]
pub fn url_scheme(raw: &str) -> Option<String> {
    let (scheme, _rest) = raw.split_once(':')?;
    let bytes = scheme.as_bytes();
    if !bytes.first().is_some_and(u8::is_ascii_alphabetic) {
        return None;
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        return None;
    }
    Some(scheme.to_ascii_lowercase())
}

/// Returns `true` only for `http://` and `https://` URLs with a non-empty host, no whitespace in
/// the authority, and no ASCII control characters anywhere in the trimmed URL.
///
/// Matches scheme prefixes on `as_bytes()` so multi-byte UTF-8 input can never panic.
#[must_use]
pub fn is_http_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    if bytes.iter().any(|&b| b < 0x20 || b == 0x7f) {
        return false;
    }
    let rest = if bytes.len() >= 7 && bytes[..7].eq_ignore_ascii_case(b"http://") {
        &trimmed[7..]
    } else if bytes.len() >= 8 && bytes[..8].eq_ignore_ascii_case(b"https://") {
        &trimmed[8..]
    } else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() || authority.chars().any(char::is_whitespace) {
        return false;
    }
    let hostport = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
    if let Some(after_open) = hostport.strip_prefix('[') {
        after_open
            .split_once(']')
            .is_some_and(|(ipv6, _)| !ipv6.is_empty())
    } else {
        let host = hostport.split_once(':').map_or(hostport, |(h, _)| h);
        !host.is_empty()
    }
}

/// Percent-encodes UTF-8 bytes for a W3C Scroll-to-Text-Fragment directive, escaping `-` (`%2D`),
/// `,` (`%2C`), `&` (`%26`), spaces, punctuation, and non-ASCII bytes.
#[must_use]
pub fn encode_text_fragment(text: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() {
            out.push(char::from(byte));
        } else {
            out.push('%');
            out.push(char::from(HEX[usize::from(byte >> 4)]));
            out.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    out
}

/// Maximum character length of a W3C `#:~:text=` excerpt before word-boundary truncation.
const MAX_FRAGMENT_CHARS: usize = 120;

/// Truncates `text` to at most `max_chars` characters, preferring a word boundary. Falls back to
/// a hard character cap only when the first word itself exceeds `max_chars`.
fn truncate_word_boundary(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut out = String::new();
    let mut used = 0usize;
    for word in text.split_whitespace() {
        let wlen = word.chars().count();
        let added = if out.is_empty() { wlen } else { wlen + 1 };
        if used + added > max_chars {
            if out.is_empty() {
                return word.chars().take(max_chars).collect();
            }
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
        used += added;
    }
    out
}

/// Extracts a clean 3–8 word excerpt (trimmed of newlines and control chars) for `#:~:text=`.
#[must_use]
pub fn extract_fragment_excerpt(text: &str) -> Option<String> {
    let cleaned: String = text
        .chars()
        .map(|c| {
            if c.is_control() || c.is_whitespace() {
                ' '
            } else {
                c
            }
        })
        .collect();
    let words: Vec<&str> = cleaned
        .split_whitespace()
        .take(MAX_FRAGMENT_WORDS)
        .collect();
    if words.is_empty() {
        return None;
    }
    let excerpt = words.join(" ");
    let bounded = truncate_word_boundary(&excerpt, MAX_FRAGMENT_CHARS);
    let trimmed = bounded.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Extracts a contiguous excerpt from `clip_text` matching `query` when possible, so multi-word
/// non-contiguous search queries still produce a valid W3C `#:~:text=` highlight.
fn extract_matching_fragment_excerpt(clip_text: &str, query: &str) -> Option<String> {
    let cleaned: String = clip_text
        .chars()
        .map(|c| {
            if c.is_control() || c.is_whitespace() {
                ' '
            } else {
                c
            }
        })
        .collect();
    let words: Vec<&str> = cleaned.split_whitespace().collect();
    if words.is_empty() {
        return None;
    }
    let terms: Vec<String> = query
        .split_whitespace()
        .filter(|w| !w.contains(':'))
        .map(|w| {
            w.trim_matches(|c: char| !c.is_alphanumeric())
                .to_ascii_lowercase()
        })
        .filter(|t| !t.is_empty())
        .collect();
    let word_matches = |w: &str, term: &str| w.to_ascii_lowercase().contains(term);

    let start = if !terms.is_empty() {
        // Prefer an exact contiguous match of all query terms, else first matching term.
        let phrase_start = if terms.len() <= words.len() {
            (0..=words.len() - terms.len()).find(|&i| {
                terms
                    .iter()
                    .enumerate()
                    .all(|(offset, term)| word_matches(words[i + offset], term))
            })
        } else {
            None
        };
        phrase_start.or_else(|| {
            words
                .iter()
                .position(|w| terms.iter().any(|term| word_matches(w, term)))
        })
    } else {
        None
    };

    let slice = match start {
        Some(idx) => {
            let end = (idx + MAX_FRAGMENT_WORDS).min(words.len());
            &words[idx..end]
        }
        None => &words[..MAX_FRAGMENT_WORDS.min(words.len())],
    };
    let excerpt = slice.join(" ");
    let bounded = truncate_word_boundary(&excerpt, MAX_FRAGMENT_CHARS);
    let trimmed = bounded.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Builds a W3C Scroll-to-Text-Fragment URL (`#:~:text=...`) for `http://` and `https://` URLs.
/// Strips any existing `#...` fragment before appending. Returns `None` for non-HTTP(S) schemes
/// or empty text.
#[must_use]
pub fn build_fragment_url(source_url: &str, text: Option<&str>) -> Option<String> {
    let trimmed = source_url.trim();
    if !is_http_url(trimmed) {
        return None;
    }
    let excerpt = text.and_then(extract_fragment_excerpt)?;
    let base = trimmed.split('#').next().unwrap_or(trimmed);
    Some(format!("{base}#:~:text={}", encode_text_fragment(&excerpt)))
}

/// Opens an `http://` or `https://` URL via the platform browser launcher (`open` on macOS,
/// `xdg-open` on Linux). Refuses all other schemes and fails loudly with stderr on non-zero exit.
#[expect(
    clippy::disallowed_methods,
    reason = "home(process): explicit `shelf back --open` launches the user's browser for http/https URLs only"
)]
pub fn default_open_url(url: &str) -> Result<(), CmdError> {
    if !is_http_url(url) {
        let scheme = url_scheme(url).unwrap_or_else(|| "unknown".to_owned());
        return Err(CmdError::new(
            WireErrorCode::InvalidArgument,
            format!("refusing to open non-http(s) URL scheme ({scheme})"),
        ));
    }
    let trimmed_url = url.trim();
    #[cfg(target_os = "macos")]
    let output = Command::new("/usr/bin/open")
        .args(["--", trimmed_url])
        .output()
        .map_err(|e| {
            CmdError::new(
                WireErrorCode::Internal,
                format!("failed to run /usr/bin/open: {e}"),
            )
        })?;
    // Linux `xdg-open` rejects `--` as an unexpected option; `is_http_url` guarantees the trimmed
    // URL begins with `http://` or `https://` (never `-`).
    #[cfg(not(target_os = "macos"))]
    let output = Command::new("xdg-open")
        .arg(trimmed_url)
        .output()
        .map_err(|e| {
            CmdError::new(
                WireErrorCode::Internal,
                format!("failed to run xdg-open: {e}"),
            )
        })?;
    #[cfg(target_os = "macos")]
    let program = "/usr/bin/open";
    #[cfg(not(target_os = "macos"))]
    let program = "xdg-open";
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let msg = stderr.trim();
        return Err(CmdError::new(
            WireErrorCode::Internal,
            if msg.is_empty() {
                format!("{program} exited with {}", output.status)
            } else {
                format!("{program} failed ({}): {msg}", output.status)
            },
        ));
    }
    Ok(())
}

/// Returns `true` when tests or `--fake-platform` should avoid launching a real browser.
#[must_use]
pub fn fake_platform_active(flag: bool) -> bool {
    flag || std::env::var("SHELF_FAKE_PLATFORM")
        .ok()
        .is_some_and(|v| v == "1")
}

/// Executes `shelf back` using the real platform opener (or a no-op under fake platform mode).
pub fn run_back(
    store: &ShelfStore,
    clock: &dyn Clock,
    target: &str,
    open: bool,
    fake_platform: bool,
) -> Result<BackResult, CmdError> {
    if fake_platform_active(fake_platform) {
        run_back_with_opener(store, clock, target, open, |_| Ok(()))
    } else {
        run_back_with_opener(store, clock, target, open, default_open_url)
    }
}

/// Executes `shelf back` with an injectable opener closure for deterministic tests.
pub fn run_back_with_opener(
    store: &ShelfStore,
    clock: &dyn Clock,
    target: &str,
    open: bool,
    opener: impl FnOnce(&str) -> Result<(), CmdError>,
) -> Result<BackResult, CmdError> {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return Err(CmdError::new(
            WireErrorCode::InvalidArgument,
            "usage: shelf back <id-or-query|-> [--open] [--json]",
        ));
    }
    let now = clock.now_unix_ms();
    let (item, matched_by) = resolve_back_item(store, clock, trimmed, now)?;
    let short = short_id(store, item.id)?;
    let source_url = item
        .source_url
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .map(ToOwned::to_owned)
        .ok_or_else(|| {
            CmdError::new(
                WireErrorCode::NotFound,
                format!("clip {short} has no source_url"),
            )
        })?;
    let openable = is_http_url(&source_url);
    let fragment_url = if openable {
        let excerpt = if matched_by == "search" && !looks_like_filter_only(trimmed) {
            non_empty_trimmed(&item.preview_text)
                .and_then(|t| extract_matching_fragment_excerpt(t, trimmed))
                .or_else(|| extract_fragment_excerpt(trimmed))
        } else {
            non_empty_trimmed(&item.preview_text).and_then(extract_fragment_excerpt)
        };
        excerpt.map(|ex| {
            let base = source_url.split('#').next().unwrap_or(&source_url);
            format!("{base}#:~:text={}", encode_text_fragment(&ex))
        })
    } else {
        None
    };

    let mut opened = false;
    if open {
        if !openable {
            let scheme = url_scheme(&source_url).unwrap_or_else(|| "unknown".to_owned());
            return Err(CmdError::new(
                WireErrorCode::InvalidArgument,
                format!(
                    "refusing to open non-http(s) URL scheme ({scheme}); only http:// and https:// URLs are openable"
                ),
            ));
        }
        let target_url = fragment_url.as_deref().unwrap_or(source_url.as_str());
        opener(target_url)?;
        opened = true;
    }

    Ok(BackResult {
        item_id: item.id.to_string(),
        short_id: short,
        source_url,
        fragment_url,
        openable,
        opened,
        source_name: item.source_app.as_ref().map(|a| a.name.clone()),
        updated_at_ms: item.updated_at_ms,
        matched_by,
    })
}

/// Formats human-readable output for [`BackResult`].
#[must_use]
pub fn format_back_text(res: &BackResult, now_ms: u64) -> String {
    let url = res.fragment_url.as_deref().unwrap_or(&res.source_url);
    let mut out = format!("id         {}\n", res.short_id);
    out.push_str(&format!("url        {}\n", clean_one_line(url)));
    if let Some(src) = &res.source_name {
        out.push_str(&format!("source     {}\n", clean_one_line(src)));
    }
    out.push_str(&format!(
        "age        {}\n",
        format_age(res.updated_at_ms, now_ms)
    ));
    out.push_str(&format!("matched    {}\n", res.matched_by));
    if res.opened {
        out.push_str("opened     yes\n");
    } else if !res.openable {
        let scheme = url_scheme(&res.source_url).unwrap_or_else(|| "unknown".to_owned());
        out.push_str(&format!("openable   no ({scheme} scheme)\n"));
    }
    out
}

/// Executes `shelf where <id> [--limit N]`.
pub fn run_where(
    store: &ShelfStore,
    clock: &dyn Clock,
    target: &str,
    limit: usize,
) -> Result<WhereResult, CmdError> {
    let bounded_limit = limit.clamp(1, MAX_WHERE_LIMIT);
    let now = clock.now_unix_ms();
    let item = resolve_local_id_item(store, target, now)?;
    let short = short_id(store, item.id)?;

    let where_events = store.where_events_for_item(item.id, bounded_limit)?;
    let mut keyed: Vec<(u64, i64, WhereEventRow)> = where_events
        .into_iter()
        .map(|ev| {
            (
                ev.at_ms,
                ev.seq,
                WhereEventRow {
                    at_ms: ev.at_ms,
                    kind: ev.kind,
                    app_name: ev.app_name,
                    app_bundle_id: ev.app_bundle_id,
                    detail: ev.detail,
                },
            )
        })
        .collect();
    keyed.sort_by_key(|(at_ms, seq, _)| (std::cmp::Reverse(*at_ms), std::cmp::Reverse(*seq)));
    keyed.truncate(bounded_limit);
    let rows: Vec<WhereEventRow> = keyed.into_iter().map(|(_, _, row)| row).collect();

    let mut pasted_count = 0usize;
    let mut copied_out_count = 0usize;
    let mut copy_count = 0usize;
    for row in &rows {
        match row.kind.as_str() {
            "pasted" => pasted_count += 1,
            "copied_out" => copied_out_count += 1,
            "copied" | "copied_again" | "stored" => copy_count += 1,
            _ => {}
        }
    }

    Ok(WhereResult {
        item_id: item.id.to_string(),
        short_id: short,
        pasted_count,
        copied_out_count,
        copy_count,
        events: rows,
    })
}

/// Formats human-readable output for [`WhereResult`].
#[must_use]
pub fn format_where_text(res: &WhereResult, now_ms: u64) -> String {
    let mut out = format!(
        "item {} · {} pastes · {} copies out · {} captures\n",
        res.short_id, res.pasted_count, res.copied_out_count, res.copy_count
    );
    let landings: Vec<&WhereEventRow> = res
        .events
        .iter()
        .filter(|e| matches!(e.kind.as_str(), "pasted" | "copied_out"))
        .collect();
    let captures: Vec<&WhereEventRow> = res
        .events
        .iter()
        .filter(|e| matches!(e.kind.as_str(), "copied" | "copied_again" | "stored"))
        .collect();

    if !landings.is_empty() {
        out.push_str("\nLandings\n");
        for ev in landings {
            out.push_str(&format_where_row(ev, now_ms));
        }
    }
    if !captures.is_empty() {
        out.push_str("\nCaptures\n");
        for ev in captures {
            out.push_str(&format_where_row(ev, now_ms));
        }
    }
    if res.pasted_count == 0 {
        out.push_str(
            "\nNo pastes through Shelf recorded yet; plain Cmd+V / Ctrl+V outside Shelf is not tracked.\n",
        );
    }
    out
}

fn format_where_row(ev: &WhereEventRow, now_ms: u64) -> String {
    let app = ev
        .app_name
        .as_deref()
        .map(clean_one_line)
        .unwrap_or_else(|| "-".to_owned());
    let bundle = ev
        .app_bundle_id
        .as_deref()
        .map(clean_one_line)
        .unwrap_or_else(|| "-".to_owned());
    format!(
        "  {:<6} {:<12} {:<24} {}\n",
        format_age(ev.at_ms, now_ms),
        ev.kind,
        app,
        bundle
    )
}

fn resolve_back_item(
    store: &ShelfStore,
    clock: &dyn Clock,
    target: &str,
    now_ms: u64,
) -> Result<(ClipItem, &'static str), CmdError> {
    if target.eq_ignore_ascii_case("latest") {
        let item = store
            .latest_item(None, None)?
            .ok_or_else(|| CmdError::new(WireErrorCode::NotFound, "the shelf is empty"))?;
        return Ok((item, "id"));
    }

    if let Some(digits) = hex_id_digits(target) {
        if let Ok(full_id) = ItemId::from_str(&digits) {
            let item = store
                .get_item(full_id)?
                .filter(|i| i.deleted_at_ms.is_none())
                .ok_or_else(|| {
                    CmdError::new(WireErrorCode::NotFound, format!("no clip {target}"))
                })?;
            return Ok((item, "id"));
        }
        let matches = store.ids_starting_with(&digits, 10)?;
        match matches.as_slice() {
            [only] => {
                let item = store
                    .get_item(*only)?
                    .filter(|i| i.deleted_at_ms.is_none())
                    .ok_or_else(|| {
                        CmdError::new(WireErrorCode::NotFound, format!("no clip {target}"))
                    })?;
                return Ok((item, "id"));
            }
            several if several.len() > 1 => {
                return Err(ambiguous_prefix_error(store, target, several, now_ms));
            }
            _ => {
                // Full 12+ hex prefix that matched no clip fails explicitly; shorter hex-like
                // words (e.g. "coffee", "facade") fall through to FTS search.
                if digits.len() >= SHORT_ID_DIGITS {
                    return Err(CmdError::new(
                        WireErrorCode::NotFound,
                        format!("no clip {target}"),
                    ));
                }
            }
        }
    }

    let query = store.parse_query(target, clock)?;
    if query == shelf_core::ParsedQuery::default() {
        return Err(CmdError::new(
            WireErrorCode::InvalidArgument,
            format!("'{target}' is not a clip ID or searchable query"),
        ));
    }
    let page = store.search(&query, 50, 0)?;
    if let Some(with_url) = page.items.iter().find(|item| {
        item.deleted_at_ms.is_none()
            && item
                .source_url
                .as_deref()
                .is_some_and(|u| !u.trim().is_empty())
    }) {
        return Ok((with_url.clone(), "search"));
    }
    if let Some(first) = page.items.first() {
        let short = short_id(store, first.id)?;
        return Err(CmdError::new(
            WireErrorCode::NotFound,
            format!(
                "matched {} clip(s) (newest: {short}), but none have a source_url",
                page.items.len()
            ),
        ));
    }
    Err(CmdError::new(
        WireErrorCode::NotFound,
        format!("no clip matches '{target}'"),
    ))
}

fn resolve_local_id_item(
    store: &ShelfStore,
    target: &str,
    now_ms: u64,
) -> Result<ClipItem, CmdError> {
    let trimmed = target.trim();
    if trimmed.eq_ignore_ascii_case("latest") {
        return store
            .latest_item(None, None)?
            .ok_or_else(|| CmdError::new(WireErrorCode::NotFound, "the shelf is empty"));
    }
    let digits = hex_id_digits(trimmed).ok_or_else(|| {
        CmdError::new(
            WireErrorCode::InvalidArgument,
            format!(
                "{trimmed} is not a clip ID; use one from shelf find/list, at least its first {MIN_ID_DIGITS} hex characters"
            ),
        )
    })?;
    let id = if let Ok(full) = ItemId::from_str(&digits) {
        full
    } else {
        let matches = store.ids_starting_with(&digits, 10)?;
        match matches.as_slice() {
            [] => {
                return Err(CmdError::new(
                    WireErrorCode::NotFound,
                    format!("no clip {trimmed}"),
                ));
            }
            [only] => *only,
            several => return Err(ambiguous_prefix_error(store, trimmed, several, now_ms)),
        }
    };
    store
        .get_item(id)?
        .filter(|i| i.deleted_at_ms.is_none())
        .ok_or_else(|| CmdError::new(WireErrorCode::NotFound, format!("no clip {id}")))
}

fn ambiguous_prefix_error(
    store: &ShelfStore,
    given: &str,
    several: &[ItemId],
    now_ms: u64,
) -> CmdError {
    let mut lines = Vec::with_capacity(several.len());
    for id in several {
        let row = match store.get_item(*id).ok().flatten() {
            Some(item) => {
                let age = format_age(item.updated_at_ms, now_ms);
                let actor = item
                    .source_app
                    .as_ref()
                    .map_or("-", |a| a.name.strip_prefix("Agent · ").unwrap_or(&a.name));
                let preview: String = item
                    .preview_text
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(40)
                    .collect();
                format!("  {id}\t{age}\t{actor}\t{preview}")
            }
            None => format!("  {id}\t-\t-\t(unavailable)"),
        };
        lines.push(row);
    }
    CmdError::new(
        WireErrorCode::InvalidArgument,
        format!("{given} matches more than one clip:\n{}", lines.join("\n")),
    )
}

fn hex_id_digits(given: &str) -> Option<String> {
    let trimmed = given.trim();
    if trimmed.is_empty() || !trimmed.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
        return None;
    }
    let compact: String = trimmed.chars().filter(|&c| c != '-').collect();
    (compact.len() >= MIN_ID_DIGITS && compact.len() <= 32).then(|| compact.to_ascii_lowercase())
}

fn short_id(store: &ShelfStore, id: ItemId) -> Result<String, CmdError> {
    let full = id.to_string();
    let mut short = full.replace('-', "");
    short.truncate(SHORT_ID_DIGITS);
    Ok(if store.ids_ever_starting_with(&short, 2)?.len() > 1 {
        full
    } else {
        short
    })
}

fn looks_like_filter_only(query: &str) -> bool {
    let words: Vec<&str> = query.split_whitespace().collect();
    !words.is_empty() && words.iter().all(|w| w.contains(':'))
}

fn non_empty_trimmed(s: &str) -> Option<&str> {
    let t = s.trim();
    (!t.is_empty()).then_some(t)
}

fn clean_one_line(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_owned()
}

fn format_age(then_ms: u64, now_ms: u64) -> String {
    let seconds = now_ms.saturating_sub(then_ms) / 1_000;
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3_600 => format!("{}m", seconds / 60),
        3_600..86_400 => format!("{}h", seconds / 3_600),
        _ => format!("{}d", seconds / 86_400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shelf_core::{FakeClock, PrivacyPolicy};
    use shelf_protocol::{ClipEvent, ClipEventKind, DeviceId};
    use shelf_store::{
        EVENT_KIND_STORED, IngestOptions, IngestSourceApp, RawRepresentation, SOURCE_URL_UTI,
        StoreConfig, ingest_clipboard_items,
    };
    use std::cell::RefCell;

    fn setup() -> (tempfile::TempDir, ShelfStore, FakeClock) {
        let dir = tempfile::tempdir().unwrap();
        let store = ShelfStore::open(
            &StoreConfig::new(dir.path().to_path_buf()),
            DeviceId::new("local:test"),
        )
        .unwrap();
        let clock = FakeClock::new(1_766_586_000_000);
        (dir, store, clock)
    }

    fn store_clip_with_url(
        store: &mut ShelfStore,
        clock: &FakeClock,
        text: &str,
        url: Option<&str>,
        app_name: &str,
    ) -> ClipItem {
        let mut reps = vec![RawRepresentation {
            uti: "public.utf8-plain-text".to_owned(),
            bytes: text.as_bytes().to_vec(),
        }];
        if let Some(u) = url {
            reps.push(RawRepresentation {
                uti: SOURCE_URL_UTI.to_owned(),
                bytes: u.as_bytes().to_vec(),
            });
        }
        let outcome = ingest_clipboard_items(
            store,
            &[reps],
            Some(&IngestSourceApp {
                bundle_id: format!("test.{app_name}"),
                name: app_name.to_owned(),
                accent_argb: None,
                icon_png: None,
            }),
            &PrivacyPolicy::default(),
            &DeviceId::new("local:test"),
            clock,
            &IngestOptions::default(),
        )
        .unwrap();
        let shelf_store::IngestOutcome::Stored { item, .. } = outcome else {
            panic!("expected Stored");
        };
        *item
    }

    #[test]
    fn text_fragment_encoding_strips_existing_hash_and_escapes_delimiters() {
        let url = build_fragment_url(
            "https://example.com/docs/guide#old-section",
            Some("hello, world - foo&bar\ncafé"),
        )
        .unwrap();
        assert!(url.starts_with("https://example.com/docs/guide#:~:text="));
        assert!(!url.contains("#old-section"));
        assert!(url.contains("hello%2C%20world%20%2D%20foo%26bar"));
        assert!(url.contains("caf%C3%A9"));

        assert!(build_fragment_url("t3code://thread/abc", Some("hello")).is_none());
        assert!(build_fragment_url("file:///tmp/a.md", Some("hello")).is_none());
        assert!(build_fragment_url("https://example.com", Some("   \n\t ")).is_none());
    }

    #[test]
    fn back_resolves_id_and_search_prefers_clips_with_url_and_blocks_non_http_open() {
        let (_dir, mut store, clock) = setup();
        let _no_url = store_clip_with_url(
            &mut store,
            &clock,
            "quartz lantern paragraph",
            None,
            "Notes",
        );
        clock.advance(10);
        let with_url = store_clip_with_url(
            &mut store,
            &clock,
            "quartz lantern overview from docs",
            Some("https://docs.example.com/quartz#top"),
            "Safari",
        );
        clock.advance(10);
        let non_http = store_clip_with_url(
            &mut store,
            &clock,
            "deep link thread clip",
            Some("t3code://thread/42"),
            "T3",
        );

        // Search matches clip with source_url and builds fragment URL.
        let opened = RefCell::new(Vec::new());
        let res = run_back_with_opener(&store, &clock, "quartz lantern", true, |u| {
            opened.borrow_mut().push(u.to_owned());
            Ok(())
        })
        .unwrap();
        assert_eq!(res.item_id, with_url.id.to_string());
        assert_eq!(res.matched_by, "search");
        assert!(res.openable);
        assert!(res.opened);
        let frag = res.fragment_url.unwrap();
        assert!(frag.starts_with("https://docs.example.com/quartz#:~:text="));
        assert_eq!(opened.borrow().as_slice(), &[frag]);

        // Non-http scheme returns source_url cleanly with openable=false and refuses --open.
        let res_t3 = run_back_with_opener(&store, &clock, &non_http.id.to_string(), false, |_| {
            panic!("should not open");
        })
        .unwrap();
        assert_eq!(res_t3.source_url, "t3code://thread/42");
        assert_eq!(res_t3.fragment_url, None);
        assert!(!res_t3.openable);
        assert!(!res_t3.opened);

        let err_open = run_back_with_opener(&store, &clock, &non_http.id.to_string(), true, |_| {
            panic!("must refuse non-http scheme");
        })
        .unwrap_err();
        assert_eq!(err_open.code, WireErrorCode::InvalidArgument);
        assert!(err_open.message.contains("t3code"));

        // Empty target rejected with usage hint.
        let err_empty = run_back_with_opener(&store, &clock, "   ", false, |_| Ok(())).unwrap_err();
        assert_eq!(err_empty.code, WireErrorCode::InvalidArgument);

        // Clip without source_url reports clearly rather than failing silently.
        let only_no_url =
            store_clip_with_url(&mut store, &clock, "unique_orphan_token_xyz", None, "Notes");
        let err_missing_url =
            run_back_with_opener(&store, &clock, &only_no_url.id.to_string(), false, |_| {
                Ok(())
            })
            .unwrap_err();
        assert_eq!(err_missing_url.code, WireErrorCode::NotFound);
        assert!(err_missing_url.message.contains("no source_url"));

        let err_search_no_url =
            run_back_with_opener(&store, &clock, "unique_orphan_token_xyz", false, |_| Ok(()))
                .unwrap_err();
        assert_eq!(err_search_no_url.code, WireErrorCode::NotFound);
        assert!(err_search_no_url.message.contains("none have a source_url"));
    }

    #[test]
    fn back_rejects_ambiguous_prefix() {
        let (_dir, mut store, clock) = setup();
        // Same clock timestamp gives identical first 12 hex digits.
        let a = store_clip_with_url(
            &mut store,
            &clock,
            "first clip",
            Some("https://a.test"),
            "A",
        );
        let b = store_clip_with_url(
            &mut store,
            &clock,
            "second clip",
            Some("https://b.test"),
            "B",
        );
        let prefix = &a.id.to_string().replace('-', "")[..12];
        assert!(b.id.to_string().replace('-', "").starts_with(prefix));

        let err = run_back_with_opener(&store, &clock, prefix, false, |_| Ok(())).unwrap_err();
        assert_eq!(err.code, WireErrorCode::InvalidArgument);
        assert!(err.message.contains("matches more than one clip"));
    }

    #[test]
    fn where_counts_landings_and_captures_and_shows_honest_empty_paste_footer() {
        let (_dir, mut store, clock) = setup();
        let item = store_clip_with_url(&mut store, &clock, "where target", None, "Safari");

        store
            .record_kind_event(
                1_000,
                Some(item.id),
                EVENT_KIND_STORED,
                Some("Safari"),
                Some("com.apple.Safari"),
            )
            .unwrap();
        let empty = run_where(&store, &clock, &item.id.to_string(), DEFAULT_WHERE_LIMIT).unwrap();
        assert_eq!(empty.pasted_count, 0);
        assert_eq!(empty.copied_out_count, 0);
        assert_eq!(empty.copy_count, 1);
        let text_empty = format_where_text(&empty, clock.now_unix_ms());
        assert!(text_empty.contains("No pastes through Shelf recorded yet"));

        store
            .record_event_returning_seq(&ClipEvent {
                at_ms: 2_000,
                item_id: Some(item.id),
                kind: ClipEventKind::CopiedOut,
                app_bundle_id: Some("com.apple.Terminal".to_owned()),
                app_name: Some("Terminal".to_owned()),
                detail: None,
            })
            .unwrap();
        store
            .record_event_returning_seq(&ClipEvent {
                at_ms: 3_000,
                item_id: Some(item.id),
                kind: ClipEventKind::Pasted,
                app_bundle_id: Some("dev.zed.Zed".to_owned()),
                app_name: Some("Zed".to_owned()),
                detail: None,
            })
            .unwrap();

        let res = run_where(&store, &clock, &item.id.to_string(), DEFAULT_WHERE_LIMIT).unwrap();
        assert_eq!(res.pasted_count, 1);
        assert_eq!(res.copied_out_count, 1);
        assert_eq!(res.copy_count, 1);
        let text = format_where_text(&res, clock.now_unix_ms());
        assert!(text.contains("1 pastes"));
        assert!(text.contains("1 copies out"));
        assert!(text.contains("1 captures"));
        assert!(text.contains("Zed"));
        assert!(text.contains("Terminal"));
        assert!(!text.contains("No pastes through Shelf recorded yet"));
        // Stored row must not map actor_name into app_bundle_id.
        let stored_row = res
            .events
            .iter()
            .find(|e| e.kind == EVENT_KIND_STORED)
            .unwrap();
        assert_eq!(stored_row.app_name.as_deref(), Some("Safari"));
        assert_eq!(stored_row.app_bundle_id, None);
    }

    #[test]
    fn is_http_url_handles_multibyte_utf8_and_rejects_bad_hosts_or_control_chars() {
        assert!(!is_http_url("abcdefé"));
        assert!(!is_http_url("abcdefgé"));
        assert!(!is_http_url("éééé"));
        assert!(!is_http_url("https://   /x"));
        assert!(!is_http_url("https://example.com/\nfoo"));
        assert!(!is_http_url("https://example.com/\x7ffoo"));
        assert!(!is_http_url("https://:8080/x"));
        assert!(!is_http_url("https://user@/x"));
        assert!(!is_http_url("https://[]/x"));
        assert!(!is_http_url("https://foo bar.example/x"));
        assert!(is_http_url("http://example.com"));
        assert!(is_http_url("  HTTPS://Example.COM:8080/path?a=1  "));
        assert!(is_http_url("https://[::1]:8080/ok"));
        assert!(is_http_url("https://user:pass@example.com/ok"));
    }

    #[test]
    fn fragment_excerpt_truncates_on_word_boundary_and_search_uses_clip_text() {
        let long = format!(
            "{} {} {} {} {} {} {} {}",
            "a".repeat(30),
            "b".repeat(30),
            "c".repeat(30),
            "d".repeat(30),
            "e".repeat(30),
            "f".repeat(30),
            "g".repeat(30),
            "h".repeat(30)
        );
        let excerpt = extract_fragment_excerpt(&long).unwrap();
        assert!(excerpt.chars().count() <= MAX_FRAGMENT_CHARS);
        // Must end on a complete word boundary (all 'c's, never partial 'd's).
        assert!(excerpt.ends_with(&"c".repeat(30)), "got: {excerpt}");

        let (_dir, mut store, clock) = setup();
        let clip = store_clip_with_url(
            &mut store,
            &clock,
            "alpha beta gamma delta epsilon zeta eta theta iota",
            Some("https://example.com/article"),
            "Safari",
        );
        let res = run_back_with_opener(&store, &clock, "gamma iota", false, |_| Ok(())).unwrap();
        assert_eq!(res.item_id, clip.id.to_string());
        let frag = res.fragment_url.unwrap();
        assert!(
            frag.contains("gamma%20delta%20epsilon%20zeta%20eta%20theta%20iota"),
            "expected contiguous clip excerpt instead of raw non-contiguous query, got: {frag}"
        );
    }

    #[test]
    fn where_tie_breaks_same_ms_events_by_seq_desc() {
        let (_dir, mut store, clock) = setup();
        let item = store_clip_with_url(&mut store, &clock, "tie break", None, "Safari");
        store
            .record_event_returning_seq(&ClipEvent {
                at_ms: 5_000,
                item_id: Some(item.id),
                kind: ClipEventKind::Pasted,
                app_bundle_id: Some("com.first".to_owned()),
                app_name: Some("First".to_owned()),
                detail: None,
            })
            .unwrap();
        store
            .record_event_returning_seq(&ClipEvent {
                at_ms: 5_000,
                item_id: Some(item.id),
                kind: ClipEventKind::Pasted,
                app_bundle_id: Some("com.second".to_owned()),
                app_name: Some("Second".to_owned()),
                detail: None,
            })
            .unwrap();
        let res = run_where(&store, &clock, &item.id.to_string(), DEFAULT_WHERE_LIMIT).unwrap();
        assert_eq!(res.events.len(), 2);
        assert_eq!(res.events[0].app_name.as_deref(), Some("Second"));
        assert_eq!(res.events[1].app_name.as_deref(), Some("First"));
    }
}
