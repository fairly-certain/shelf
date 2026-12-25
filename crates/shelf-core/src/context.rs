//! Deterministic, zero-dependency micro-context extractors for card footers and preview
//! passports: Unix timestamps, JWT expiry/claims, unified diff stats, and JSON top-level shape.

use shelf_protocol::{CodeLanguage, ItemDetails, TokenHint};

/// Inclusive lower bound: `2000-01-01T00:00:00Z`.
const MIN_UNIX_SECS: i64 = 946_684_800;
/// Inclusive upper bound: `2100-01-01T00:00:00Z`.
const MAX_UNIX_SECS: i64 = 4_102_444_800;
const SECS_PER_DAY: i64 = 86_400;
const MAX_JWT_BYTES: usize = 16 * 1024;

/// Non-secret header and claim summary extracted from a JWT.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JwtSummary {
    pub alg: Option<String>,
    pub iss: Option<String>,
    pub sub: Option<String>,
    pub exp_secs: Option<i64>,
}

impl JwtSummary {
    /// Formats a short status line for a card footer or preview badge.
    #[must_use]
    pub fn format_jwt_status(&self, now_secs: i64) -> String {
        if let Some(exp) = self.exp_secs {
            let delta = exp.saturating_sub(now_secs);
            if delta >= 0 {
                format!("JWT · expires in {}", format_compact_duration(delta))
            } else {
                format!(
                    "JWT · expired {} ago",
                    format_compact_duration(delta.unsigned_abs())
                )
            }
        } else if let Some(alg) = &self.alg {
            format!("JWT · {alg}")
        } else {
            "JWT".to_owned()
        }
    }
}

/// Line and file counts summarised from a unified diff.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiffSummary {
    pub added: usize,
    pub removed: usize,
    pub files: usize,
}

impl DiffSummary {
    /// Formats a compact diff summary such as `"+42 -11 · 3 files"`.
    #[must_use]
    pub fn format_summary(self) -> String {
        let noun = if self.files == 1 { "file" } else { "files" };
        format!("+{} -{} · {} {noun}", self.added, self.removed, self.files)
    }
}

/// Top-level shape summary of a JSON object or array.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JsonSummary {
    pub is_array: bool,
    pub len: usize,
}

impl JsonSummary {
    /// Formats a compact JSON shape summary such as `"5 keys"` or `"12 items"`.
    #[must_use]
    pub fn format_summary(self) -> String {
        if self.is_array {
            let noun = if self.len == 1 { "item" } else { "items" };
            format!("{} {noun}", self.len)
        } else {
            let noun = if self.len == 1 { "key" } else { "keys" };
            format!("{} {noun}", self.len)
        }
    }
}

/// Recognises a 10-digit Unix seconds or 13-digit Unix milliseconds timestamp between year 2000
/// and year 2100, returning Unix seconds.
#[must_use]
pub fn decode_unix_timestamp(text: &str) -> Option<i64> {
    let trimmed = text.trim();
    if !matches!(trimmed.len(), 10 | 13) || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let raw: i64 = trimmed.parse().ok()?;
    let secs = if trimmed.len() == 13 {
        raw / 1_000
    } else {
        raw
    };
    (MIN_UNIX_SECS..=MAX_UNIX_SECS)
        .contains(&secs)
        .then_some(secs)
}

/// Formats a Unix timestamp in seconds as `"YYYY-MM-DD HH:MM:SS UTC"` using Howard Hinnant's
/// `civil_from_days` algorithm.
#[must_use]
pub fn format_utc_timestamp(unix_secs: i64) -> String {
    let days = unix_secs.div_euclid(SECS_PER_DAY);
    let secs_of_day = unix_secs.rem_euclid(SECS_PER_DAY);
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;

    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };

    format!("{y:04}-{m:02}-{d:02} {hour:02}:{minute:02}:{second:02} UTC")
}

/// Decodes a JWT header and payload without verifying its signature or logging secret claims.
#[must_use]
pub fn inspect_jwt(text: &str) -> Option<JwtSummary> {
    let trimmed = text.trim();
    if trimmed.len() > MAX_JWT_BYTES || !trimmed.starts_with("eyJ") {
        return None;
    }
    let mut parts = trimmed.split('.');
    let header_b64 = parts.next()?;
    let payload_b64 = parts.next()?;
    let sig_b64 = parts.next()?;
    if parts.next().is_some()
        || header_b64.is_empty()
        || payload_b64.is_empty()
        || sig_b64.is_empty()
    {
        return None;
    }
    if !sig_b64
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }

    let header_bytes = decode_base64url(header_b64)?;
    let payload_bytes = decode_base64url(payload_b64)?;
    let header = std::str::from_utf8(&header_bytes).ok()?.trim();
    let payload = std::str::from_utf8(&payload_bytes).ok()?.trim();
    if !header.starts_with('{') || !payload.starts_with('{') {
        return None;
    }

    Some(JwtSummary {
        alg: json_object_string(header, "alg"),
        iss: json_object_string(payload, "iss"),
        sub: json_object_string(payload, "sub"),
        exp_secs: json_object_i64(payload, "exp"),
    })
}

/// Counts added lines, removed lines, and touched files in a unified diff.
#[must_use]
pub fn inspect_diff(text: &str) -> Option<DiffSummary> {
    let trimmed = text.trim();
    let mut git_files = 0usize;
    let mut plus_headers = 0usize;
    let mut minus_headers = 0usize;
    let mut saw_hunk = false;
    let mut in_hunk = false;
    let mut added = 0usize;
    let mut removed = 0usize;

    for line in trimmed.lines() {
        if line.starts_with("diff --git ") {
            git_files += 1;
            in_hunk = false;
            continue;
        }
        if line.starts_with("@@ -") {
            saw_hunk = true;
            in_hunk = true;
            continue;
        }
        if line.starts_with("+++ ") {
            plus_headers += 1;
            in_hunk = false;
            continue;
        }
        if line.starts_with("--- ") {
            minus_headers += 1;
            in_hunk = false;
            continue;
        }
        if in_hunk {
            if line.starts_with('+') {
                added += 1;
            } else if line.starts_with('-') {
                removed += 1;
            }
        }
    }

    let is_diff = git_files > 0 || (saw_hunk && (plus_headers > 0 || minus_headers > 0));
    if !is_diff {
        return None;
    }
    let files = if git_files > 0 {
        git_files
    } else {
        plus_headers.max(minus_headers).max(1)
    };
    Some(DiffSummary {
        added,
        removed,
        files,
    })
}

/// Computes the top-level key or element count of a complete JSON object or array without
/// allocating a DOM.
#[must_use]
pub fn inspect_json_shape(text: &str) -> Option<JsonSummary> {
    let s = text.trim().as_bytes();
    if s.len() < 2 {
        return None;
    }
    let is_array = match (s[0], s[s.len() - 1]) {
        (b'{', b'}') => false,
        (b'[', b']') => true,
        _ => return None,
    };

    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    let mut top_commas = 0usize;
    let mut has_content = false;

    for (idx, &b) in s.iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        if depth == 1 && !b.is_ascii_whitespace() && b != b'}' && b != b']' {
            has_content = true;
        }
        match b {
            b'"' => in_string = true,
            b'{' | b'[' => depth += 1,
            b'}' | b']' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 && idx + 1 != s.len() {
                    return None;
                }
            }
            b',' if depth == 1 => top_commas += 1,
            _ => {}
        }
    }

    if in_string || depth != 0 {
        return None;
    }
    let len = if has_content { top_commas + 1 } else { 0 };
    Some(JsonSummary { is_array, len })
}

/// Single concise micro-context fact fit for a clip card footer.
#[must_use]
pub fn card_micro_fact(details: &ItemDetails, preview_text: &str, now_ms: u64) -> Option<String> {
    let now_secs = i64::try_from(now_ms / 1_000).unwrap_or(0);
    match details {
        ItemDetails::Text(meta) => match meta.token_hint {
            Some(TokenHint::UnixTimestamp) => {
                decode_unix_timestamp(preview_text).map(format_utc_timestamp)
            }
            Some(TokenHint::Jwt) => {
                inspect_jwt(preview_text).map(|jwt| jwt.format_jwt_status(now_secs))
            }
            None => {
                if let Some(secs) = decode_unix_timestamp(preview_text) {
                    Some(format_utc_timestamp(secs))
                } else {
                    inspect_jwt(preview_text).map(|jwt| jwt.format_jwt_status(now_secs))
                }
            }
            Some(_) => None,
        },
        ItemDetails::Code(meta) => match meta.language {
            CodeLanguage::Diff => inspect_diff(preview_text).map(DiffSummary::format_summary),
            CodeLanguage::Json => inspect_json_shape(preview_text).map(JsonSummary::format_summary),
            _ => None,
        },
        _ => None,
    }
}

/// Extra human-readable passport lines for the preview pane.
#[must_use]
pub fn preview_extra_facts(details: &ItemDetails, preview_text: &str, now_ms: u64) -> Vec<String> {
    let now_secs = i64::try_from(now_ms / 1_000).unwrap_or(0);
    let mut facts = Vec::new();
    match details {
        ItemDetails::Text(meta) => {
            if matches!(meta.token_hint, Some(TokenHint::UnixTimestamp) | None)
                && let Some(secs) = decode_unix_timestamp(preview_text)
            {
                facts.push(format_utc_timestamp(secs));
                return facts;
            }
            if matches!(meta.token_hint, Some(TokenHint::Jwt) | None)
                && let Some(jwt) = inspect_jwt(preview_text)
            {
                facts.push(jwt.format_jwt_status(now_secs));
                if let Some(alg) = jwt.alg {
                    facts.push(format!("alg: {alg}"));
                }
                if let Some(iss) = jwt.iss {
                    facts.push(format!("iss: {iss}"));
                }
                if let Some(sub) = jwt.sub {
                    facts.push(format!("sub: {sub}"));
                }
                if let Some(exp) = jwt.exp_secs {
                    facts.push(format!("exp: {}", format_utc_timestamp(exp)));
                }
            }
        }
        ItemDetails::Code(meta) => match meta.language {
            CodeLanguage::Diff => {
                if let Some(diff) = inspect_diff(preview_text) {
                    facts.push(diff.format_summary());
                }
            }
            CodeLanguage::Json => {
                if let Some(json) = inspect_json_shape(preview_text) {
                    facts.push(json.format_summary());
                }
            }
            _ => {}
        },
        _ => {}
    }
    facts
}

fn format_compact_duration(secs: impl Into<i128>) -> String {
    let secs = secs.into().unsigned_abs();
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3_600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h", secs / 3_600)
    } else if secs < 86_400 * 365 {
        format!("{}d", secs / 86_400)
    } else {
        format!("{}y", secs / (86_400 * 365))
    }
}

fn decode_base64url(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf = 0u32;
    let mut bits = 0u8;
    for b in input.bytes() {
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            b'=' => break,
            _ => return None,
        };
        buf = (buf << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(u8::try_from((buf >> bits) & 0xff).ok()?);
        }
    }
    Some(out)
}

fn json_object_string(json: &str, key: &str) -> Option<String> {
    let val = json_object_value_slice(json, key)?;
    if !val.starts_with('"') {
        return None;
    }
    parse_json_string(val).map(|(s, _)| s)
}

fn json_object_i64(json: &str, key: &str) -> Option<i64> {
    let val = json_object_value_slice(json, key)?;
    let end = val
        .find(|c: char| !c.is_ascii_digit() && c != '-')
        .unwrap_or(val.len());
    val.get(..end)?.parse().ok()
}

/// Returns the trimmed slice starting at the value of top-level `key` in a JSON object.
fn json_object_value_slice<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let mut rest = json.trim().strip_prefix('{')?;
    loop {
        rest = rest.trim_start();
        if rest.is_empty() || rest.starts_with('}') {
            return None;
        }
        if !rest.starts_with('"') {
            return None;
        }
        let (field, after_key) = parse_json_string(rest)?;
        let after_colon = after_key.trim_start().strip_prefix(':')?.trim_start();
        if field == key {
            return Some(after_colon);
        }
        let after_val = skip_json_value(after_colon)?;
        rest = after_val.trim_start();
        rest = rest.strip_prefix(',')?;
    }
}

fn parse_json_string(s: &str) -> Option<(String, &str)> {
    let mut chars = s.strip_prefix('"')?.char_indices();
    let mut out = String::new();
    while let Some((idx, ch)) = chars.next() {
        match ch {
            '"' => {
                let tail_start = idx + 1;
                return Some((out, &s[1 + tail_start..]));
            }
            '\\' => {
                let (_, esc) = chars.next()?;
                match esc {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    '/' => out.push('/'),
                    'b' => out.push('\x08'),
                    'f' => out.push('\x0c'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    'u' => {
                        let mut hex = String::with_capacity(4);
                        for _ in 0..4 {
                            hex.push(chars.next()?.1);
                        }
                        let code = u32::from_str_radix(&hex, 16).ok()?;
                        if let Some(c) = char::from_u32(code) {
                            out.push(c);
                        }
                    }
                    other => out.push(other),
                }
            }
            other => out.push(other),
        }
    }
    None
}

fn skip_json_value(s: &str) -> Option<&str> {
    let trimmed = s.trim_start();
    if trimmed.starts_with('"') {
        return parse_json_string(trimmed).map(|(_, tail)| tail);
    }
    let bytes = trimmed.as_bytes();
    if bytes.first().is_some_and(|b| matches!(b, b'{' | b'[')) {
        let mut depth = 0usize;
        let mut in_string = false;
        let mut escaped = false;
        for (idx, &b) in bytes.iter().enumerate() {
            if in_string {
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == b'"' {
                    in_string = false;
                }
                continue;
            }
            match b {
                b'"' => in_string = true,
                b'{' | b'[' => depth += 1,
                b'}' | b']' => {
                    depth = depth.checked_sub(1)?;
                    if depth == 0 {
                        return Some(&trimmed[idx + 1..]);
                    }
                }
                _ => {}
            }
        }
        return None;
    }
    let end = trimmed.find([',', '}', ']']).unwrap_or(trimmed.len());
    Some(&trimmed[end..])
}

#[cfg(test)]
mod tests {
    use shelf_protocol::{CodeMeta, TextMeta};

    use super::*;

    fn b64url_encode(input: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut out = String::new();
        for chunk in input.chunks(3) {
            let b0 = chunk[0];
            let b1 = chunk.get(1).copied().unwrap_or(0);
            let b2 = chunk.get(2).copied().unwrap_or(0);
            out.push(char::from(TABLE[usize::from(b0 >> 2)]));
            out.push(char::from(
                TABLE[usize::from(((b0 & 0x03) << 4) | (b1 >> 4))],
            ));
            if chunk.len() > 1 {
                out.push(char::from(
                    TABLE[usize::from(((b1 & 0x0f) << 2) | (b2 >> 6))],
                ));
            }
            if chunk.len() > 2 {
                out.push(char::from(TABLE[usize::from(b2 & 0x3f)]));
            }
        }
        out
    }

    #[test]
    fn decodes_and_formats_unix_timestamps() {
        assert_eq!(decode_unix_timestamp("1798070400"), Some(1_798_070_400));
        assert_eq!(decode_unix_timestamp("1798070400123"), Some(1_798_070_400));
        assert_eq!(decode_unix_timestamp("  1798070400\n"), Some(1_798_070_400));
        assert_eq!(decode_unix_timestamp("12345"), None);
        assert_eq!(decode_unix_timestamp("0100000000"), None);
        assert_eq!(decode_unix_timestamp("9999999999"), None);

        assert_eq!(format_utc_timestamp(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(
            format_utc_timestamp(1_709_164_800),
            "2024-02-29 00:00:00 UTC"
        );
        assert_eq!(
            format_utc_timestamp(1_798_070_400),
            "2026-12-24 00:00:00 UTC"
        );
    }

    #[test]
    fn inspects_jwt_claims_and_expiry_status() {
        let now = 1_800_000_000i64;
        let header = b64url_encode(br#"{"alg":"HS256","typ":"JWT"}"#);
        let payload = b64url_encode(
            format!(
                r#"{{"nested":{{"exp":123}},"iss":"auth.shelf.local","sub":"user-1","exp":{}}}"#,
                now + 42 * 60 + 10
            )
            .as_bytes(),
        );
        let token = format!("{header}.{payload}.sig_part");
        let summary = inspect_jwt(&token).unwrap();
        assert_eq!(summary.alg.as_deref(), Some("HS256"));
        assert_eq!(summary.iss.as_deref(), Some("auth.shelf.local"));
        assert_eq!(summary.sub.as_deref(), Some("user-1"));
        assert_eq!(summary.exp_secs, Some(now + 42 * 60 + 10));
        assert_eq!(summary.format_jwt_status(now), "JWT · expires in 42m");
        assert_eq!(
            summary.format_jwt_status(now + 42 * 60 + 10 + 3 * 86_400 + 60),
            "JWT · expired 3d ago"
        );
    }

    #[test]
    fn inspects_diff_and_json_shape() {
        let diff = "\
diff --git a/src/a.rs b/src/a.rs
--- a/src/a.rs
+++ b/src/a.rs
@@ -1,2 +1,3 @@
-old
+new
+newer
diff --git a/src/b.rs b/src/b.rs
--- a/src/b.rs
+++ b/src/b.rs
@@ -1,1 +1,2 @@
 keep
+extra
";
        assert_eq!(
            inspect_diff(diff),
            Some(DiffSummary {
                added: 3,
                removed: 1,
                files: 2,
            })
        );
        assert_eq!(
            inspect_diff(diff).unwrap().format_summary(),
            "+3 -1 · 2 files"
        );
        assert_eq!(inspect_diff("just plain text"), None);

        assert_eq!(
            inspect_json_shape(r#"{"a": 1, "b": {"x": 2, "y": 3}, "c": "x,y"}"#),
            Some(JsonSummary {
                is_array: false,
                len: 3,
            })
        );
        assert_eq!(
            inspect_json_shape(r#"[{"k": 1}, [2, 3]]"#),
            Some(JsonSummary {
                is_array: true,
                len: 2,
            })
        );
        assert_eq!(
            inspect_json_shape("{}"),
            Some(JsonSummary {
                is_array: false,
                len: 0,
            })
        );
        assert_eq!(inspect_json_shape(r#"{"a": 1"#), None);
    }

    #[test]
    fn builds_card_micro_fact_and_preview_passport_facts() {
        let ts_details = ItemDetails::Text(TextMeta {
            char_count: 10,
            word_count: 1,
            line_count: 1,
            token_hint: Some(TokenHint::UnixTimestamp),
        });
        assert_eq!(
            card_micro_fact(&ts_details, "1798070400", 1_800_000_000_000).as_deref(),
            Some("2026-12-24 00:00:00 UTC")
        );

        let json_details = ItemDetails::Code(CodeMeta {
            language: CodeLanguage::Json,
            line_count: 1,
            char_count: 12,
        });
        assert_eq!(
            card_micro_fact(&json_details, r#"{"one":1}"#, 0).as_deref(),
            Some("1 key")
        );
        assert_eq!(
            preview_extra_facts(&json_details, r#"{"one":1,"two":2}"#, 0),
            vec!["2 keys"]
        );

        let header = b64url_encode(br#"{"alg":"EdDSA"}"#);
        let payload = b64url_encode(br#"{"iss":"shelf","sub":"me","exp":1800003600}"#);
        let jwt = format!("{header}.{payload}.sig");
        let jwt_details = ItemDetails::Text(TextMeta {
            char_count: u32::try_from(jwt.len()).unwrap_or(0),
            word_count: 1,
            line_count: 1,
            token_hint: Some(TokenHint::Jwt),
        });
        let facts = preview_extra_facts(&jwt_details, &jwt, 1_800_000_000_000);
        assert_eq!(
            facts,
            vec![
                "JWT · expires in 1h",
                "alg: EdDSA",
                "iss: shelf",
                "sub: me",
                "exp: 2027-01-15 09:00:00 UTC",
            ]
        );
    }
}
