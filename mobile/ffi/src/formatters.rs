//! Pure UI formatters, colour/handful parsers, and clip action planners matching
//! `ClipFormatters.kt` and `AgentListenersSheet.kt`.

use url::Url;

use crate::error::{MobileError, NetworkErrorKind};
use crate::models::{InboxItem, TriggerListenerInfo};

pub const LISTEN_COMMAND: &str = "shelf --agent claude events --follow --kind trigger --forever";
const AGENT_SOURCE_PREFIX: &str = "Agent · ";
const MAX_TITLE_CHARS: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FormattedProvenance {
    pub primary: String,
    pub is_agent: bool,
    pub device_suffix: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ParsedColour {
    pub argb: u32,
    pub red: u8,
    pub green: u8,
    pub blue: u8,
    pub alpha: u8,
    pub hex_label: String,
    pub rgb_label: String,
    pub has_alpha: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ParsedHandfulSummary {
    pub count: i32,
    pub roles: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FormattedLink {
    pub host: String,
    pub path: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum ClipActionKind {
    CopyText,
    CopyLink,
    CopyImage,
    CopyHex,
    CopyRgb,
    CopyList,
    OpenLink,
    ShareText,
    ShareImage,
    Handoff,
    AskAgent,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ClipActionPlan {
    pub primary: Option<ClipActionKind>,
    pub secondary: Option<ClipActionKind>,
    pub rows: Vec<ClipActionKind>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FriendlyHost {
    pub display_name: String,
    pub raw_address: String,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum ListenerPresenceState {
    Unknown,
    Loaded {
        listeners: Vec<TriggerListenerInfo>,
        stale: bool,
    },
    Unavailable {
        detail: String,
    },
}

#[uniffi::export]
pub fn listen_command_text() -> String {
    LISTEN_COMMAND.to_string()
}

#[uniffi::export]
pub fn format_age(timestamp_ms: i64, now_ms: i64) -> String {
    if timestamp_ms <= 0 {
        return String::new();
    }
    let diff_ms = now_ms.saturating_sub(timestamp_ms);
    if diff_ms < 60_000 {
        return "now".to_string();
    }
    let secs = diff_ms / 1_000;
    if secs < 3_600 {
        return format!("{} min", secs / 60);
    }
    if secs < 86_400 {
        return format!("{} hr", secs / 3_600);
    }
    let days = secs / 86_400;
    if days == 1 {
        "1 day".to_string()
    } else if days < 7 {
        format!("{days} days")
    } else if days < 30 {
        format!("{} wk", days / 7)
    } else if days < 365 {
        format!("{} mo", days / 30)
    } else {
        format!("{} yr", days / 365)
    }
}

#[uniffi::export]
pub fn format_provenance(
    item: &InboxItem,
    multi_device: bool,
    this_phone_name: Option<String>,
) -> FormattedProvenance {
    let raw_source = item.source_app.as_deref().unwrap_or("").trim_start();
    let (has_agent_prefix, stripped_source) =
        match strip_prefix_ignore_case(raw_source, AGENT_SOURCE_PREFIX) {
            Some(rest) => (true, rest.trim()),
            None => (false, raw_source.trim()),
        };
    let actor_name = item
        .actor
        .as_ref()
        .map(|a| a.name.trim())
        .filter(|s| !s.is_empty());
    let is_agent = has_agent_prefix
        || item
            .actor
            .as_ref()
            .is_some_and(|a| a.kind.eq_ignore_ascii_case("agent"));
    let site = item
        .site
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let primary = if is_agent {
        actor_name
            .or_else(|| (!stripped_source.is_empty()).then_some(stripped_source))
            .unwrap_or("Agent")
            .to_string()
    } else {
        site.or_else(|| (!stripped_source.is_empty()).then_some(stripped_source))
            .or(actor_name)
            .unwrap_or("")
            .to_string()
    };

    let raw_device = item
        .from_device
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let phone_trimmed = this_phone_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let device_label = raw_device.map(|dev| {
        if phone_trimmed.is_some_and(|phone| dev.eq_ignore_ascii_case(phone)) {
            "This phone"
        } else {
            dev
        }
    });

    let device_suffix = match device_label {
        None => None,
        Some(label) if primary.is_empty() => Some(label.to_string()),
        Some(label)
            if multi_device
                && !label.eq_ignore_ascii_case(&primary)
                && !raw_device.is_some_and(|raw| raw.eq_ignore_ascii_case(&primary)) =>
        {
            Some(format!("on {label}"))
        }
        Some(_) => None,
    };

    FormattedProvenance {
        primary,
        is_agent,
        device_suffix,
    }
}

#[uniffi::export]
pub fn format_provenance_plain_line(provenance: &FormattedProvenance) -> String {
    let mut parts: Vec<&str> = Vec::with_capacity(3);
    if !provenance.primary.is_empty() {
        parts.push(&provenance.primary);
    }
    if provenance.is_agent && !provenance.primary.eq_ignore_ascii_case("Agent") {
        parts.push("Agent");
    }
    if let Some(suffix) = provenance.device_suffix.as_deref()
        && !suffix.trim().is_empty()
    {
        parts.push(suffix);
    }
    parts.join(" · ")
}

#[uniffi::export]
pub fn parse_colour_clip(raw: &str) -> Option<ParsedColour> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Some(hex) = trimmed.strip_prefix('#') {
        return parse_hex_colour(hex);
    }
    if let Some(inner) = strip_func_call(trimmed, "rgba") {
        return parse_rgb_colour(inner, true);
    }
    if let Some(inner) = strip_func_call(trimmed, "rgb") {
        return parse_rgb_colour(inner, false);
    }
    if let Some(inner) = strip_func_call(trimmed, "hsla") {
        return parse_hsl_colour(inner, true);
    }
    if let Some(inner) = strip_func_call(trimmed, "hsl") {
        return parse_hsl_colour(inner, false);
    }
    None
}

fn parse_hex_colour(hex: &str) -> Option<ParsedColour> {
    let bytes = hex.as_bytes();
    if !bytes.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    let (r, g, b, a) = match bytes.len() {
        3 => (
            expand_nibble(bytes[0])?,
            expand_nibble(bytes[1])?,
            expand_nibble(bytes[2])?,
            255,
        ),
        4 => (
            expand_nibble(bytes[0])?,
            expand_nibble(bytes[1])?,
            expand_nibble(bytes[2])?,
            expand_nibble(bytes[3])?,
        ),
        6 => (
            parse_hex_pair(bytes[0], bytes[1])?,
            parse_hex_pair(bytes[2], bytes[3])?,
            parse_hex_pair(bytes[4], bytes[5])?,
            255,
        ),
        // CSS #RRGGBBAA order, never Android #AARRGGBB.
        8 => (
            parse_hex_pair(bytes[0], bytes[1])?,
            parse_hex_pair(bytes[2], bytes[3])?,
            parse_hex_pair(bytes[4], bytes[5])?,
            parse_hex_pair(bytes[6], bytes[7])?,
        ),
        _ => return None,
    };
    Some(build_parsed_colour(r, g, b, a))
}

fn parse_rgb_colour(inner: &str, expect_alpha: bool) -> Option<ParsedColour> {
    let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
    if expect_alpha {
        if parts.len() != 4 {
            return None;
        }
    } else if parts.len() != 3 {
        return None;
    }
    let r = parse_u8_decimal(parts[0])?;
    let g = parse_u8_decimal(parts[1])?;
    let b = parse_u8_decimal(parts[2])?;
    let a = if expect_alpha {
        parse_css_alpha(parts[3])?
    } else {
        255
    };
    Some(build_parsed_colour(r, g, b, a))
}

fn parse_hsl_colour(inner: &str, expect_alpha: bool) -> Option<ParsedColour> {
    let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
    if expect_alpha {
        if parts.len() != 4 {
            return None;
        }
    } else if parts.len() != 3 {
        return None;
    }
    let h_raw = parse_css_number(parts[0], true)?;
    let s_pct = parse_css_percent(parts[1])?;
    let l_pct = parse_css_percent(parts[2])?;
    if !(0.0..=100.0).contains(&s_pct) || !(0.0..=100.0).contains(&l_pct) {
        return None;
    }
    let a = if expect_alpha {
        parse_css_alpha(parts[3])?
    } else {
        255
    };
    let (r, g, b) = hsl_to_rgb(h_raw, s_pct / 100.0, l_pct / 100.0);
    Some(build_parsed_colour(r, g, b, a))
}

fn strip_func_call<'a>(input: &'a str, name: &str) -> Option<&'a str> {
    let rest = strip_prefix_ignore_case(input, name)?;
    let rest = rest.strip_prefix('(')?;
    rest.strip_suffix(')')
}

fn strip_prefix_ignore_case<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
    if input.len() < prefix.len() {
        return None;
    }
    let head = input.get(..prefix.len())?;
    let tail = input.get(prefix.len()..)?;
    if head.eq_ignore_ascii_case(prefix) {
        Some(tail)
    } else {
        None
    }
}

fn expand_nibble(b: u8) -> Option<u8> {
    let v = hex_val(b)?;
    Some((v << 4) | v)
}

fn parse_hex_pair(hi: u8, lo: u8) -> Option<u8> {
    Some((hex_val(hi)? << 4) | hex_val(lo)?)
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn parse_u8_decimal(s: &str) -> Option<u8> {
    if s.is_empty() || s.len() > 3 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u8>().ok()
}

fn parse_css_number(s: &str, allow_negative: bool) -> Option<f64> {
    let body = if allow_negative {
        s.strip_prefix('-').unwrap_or(s)
    } else {
        s
    };
    if body.is_empty() {
        return None;
    }
    let mut dot_count = 0usize;
    let mut digits_after_dot = 0usize;
    let mut seen_digit = false;
    for b in body.bytes() {
        match b {
            b'0'..=b'9' => {
                seen_digit = true;
                if dot_count == 1 {
                    digits_after_dot += 1;
                }
            }
            b'.' if dot_count == 0 => dot_count += 1,
            _ => return None,
        }
    }
    if !seen_digit || (dot_count == 1 && digits_after_dot == 0) {
        return None;
    }
    s.parse::<f64>().ok().filter(|v| v.is_finite())
}

fn parse_css_percent(s: &str) -> Option<f64> {
    let num = s.strip_suffix('%')?;
    parse_css_number(num, false)
}

fn parse_css_alpha(raw: &str) -> Option<u8> {
    let value = if let Some(num) = raw.strip_suffix('%') {
        let pct = parse_css_number(num, false)?;
        if !(0.0..=100.0).contains(&pct) {
            return None;
        }
        pct / 100.0
    } else {
        let num = parse_css_number(raw, false)?;
        if !(0.0..=1.0).contains(&num) {
            return None;
        }
        num
    };
    Some((value * 255.0).round().clamp(0.0, 255.0) as u8)
}

fn hsl_to_rgb(hue_deg: f64, sat: f64, light: f64) -> (u8, u8, u8) {
    let h = hue_deg.rem_euclid(360.0);
    let c = (1.0 - (2.0 * light - 1.0).abs()) * sat;
    let x = c * (1.0 - ((h / 60.0).rem_euclid(2.0) - 1.0).abs());
    let m = light - c / 2.0;
    let (r1, g1, b1) = if h < 60.0 {
        (c, x, 0.0)
    } else if h < 120.0 {
        (x, c, 0.0)
    } else if h < 180.0 {
        (0.0, c, x)
    } else if h < 240.0 {
        (0.0, x, c)
    } else if h < 300.0 {
        (x, 0.0, c)
    } else {
        (c, 0.0, x)
    };
    (
        ((r1 + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((g1 + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((b1 + m) * 255.0).round().clamp(0.0, 255.0) as u8,
    )
}

fn build_parsed_colour(r: u8, g: u8, b: u8, a: u8) -> ParsedColour {
    let argb = ((a as u32) << 24) | ((r as u32) << 16) | ((g as u32) << 8) | (b as u32);
    let has_alpha = a < 255;
    let hex_label = if has_alpha {
        format!("#{r:02X}{g:02X}{b:02X}{a:02X}")
    } else {
        format!("#{r:02X}{g:02X}{b:02X}")
    };
    let rgb_label = if has_alpha {
        format!("rgba({r}, {g}, {b}, {:.2})", f64::from(a) / 255.0)
    } else {
        format!("rgb({r}, {g}, {b})")
    };
    ParsedColour {
        argb,
        red: r,
        green: g,
        blue: b,
        alpha: a,
        hex_label,
        rgb_label,
        has_alpha,
    }
}

#[uniffi::export]
pub fn parse_handful_summary(preview_text: &str) -> Option<ParsedHandfulSummary> {
    let trimmed = preview_text.trim();
    let (count, remainder) = parse_handful_header(trimmed)?;
    let remainder = remainder.trim();
    if remainder.is_empty() {
        return Some(ParsedHandfulSummary {
            count,
            roles: Vec::new(),
        });
    }

    let mut roles = Vec::new();
    if remainder.contains('\n') {
        for line in remainder.lines().map(str::trim).filter(|l| !l.is_empty()) {
            let role = parse_handful_line_entry(line)?;
            if let Some(r) = role {
                roles.push(r);
            }
        }
    } else {
        if !remainder.starts_with("1.") {
            return None;
        }
        let mut cursor = remainder;
        let mut parsed_any = false;
        while !cursor.is_empty() {
            let (role, rest) = parse_handful_inline_entry(cursor)?;
            parsed_any = true;
            if let Some(r) = role {
                roles.push(r);
            }
            cursor = rest.trim_start();
        }
        if !parsed_any {
            return None;
        }
    }

    Some(ParsedHandfulSummary { count, roles })
}

fn parse_handful_header(s: &str) -> Option<(i32, &str)> {
    let after_handful = s.strip_prefix("Handful")?;
    if let Some(after_colon) = after_handful.strip_prefix(':') {
        let after_ws = after_colon.trim_start();
        if after_ws.len() == after_colon.len() {
            return None;
        }
        // Match ^Handful:\s+.+?\s+\((\d+)\s+items?\)(?:\s|$) by scanning candidate '(' positions
        // left to right so parenthesised titles like "Draft (v2)" parse accurately.
        for (idx, _) in after_ws.match_indices('(') {
            if idx == 0 {
                continue;
            }
            let prefix = &after_ws[..idx];
            if !prefix.ends_with(|c: char| c.is_whitespace()) || prefix.trim_end().is_empty() {
                continue;
            }
            if let Some(parsed) = parse_handful_count_suffix(&after_ws[idx..]) {
                return Some(parsed);
            }
        }
        return None;
    }

    let after_ws = after_handful.trim_start();
    if after_ws.len() == after_handful.len() {
        return None;
    }
    parse_handful_count_suffix(after_ws)
}

fn parse_handful_count_suffix(s: &str) -> Option<(i32, &str)> {
    let inside = s.strip_prefix('(')?;
    let digit_len = inside.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digit_len == 0 {
        return None;
    }
    let count = inside[..digit_len].parse::<i32>().ok()?;
    if count < 0 {
        return None;
    }
    let after_digits = &inside[digit_len..];
    let after_ws = after_digits.trim_start();
    if after_ws.len() == after_digits.len() {
        return None;
    }
    let rest = after_ws
        .strip_prefix("items")
        .or_else(|| after_ws.strip_prefix("item"))?;
    let rest = rest.strip_prefix(')')?;
    if !rest.is_empty() && !rest.starts_with(|c: char| c.is_whitespace()) {
        return None;
    }
    Some((count, rest))
}

fn parse_handful_line_entry(line: &str) -> Option<Option<String>> {
    let rest = consume_entry_number(line)?;
    if let Some(bracket_rest) = rest.strip_prefix('[') {
        let close = bracket_rest.find(']')?;
        let role = bracket_rest[..close].trim();
        let after_role = bracket_rest[close + 1..].trim_start();
        let token_len = after_role
            .bytes()
            .take_while(|b| !b.is_ascii_whitespace())
            .count();
        if token_len == 0 {
            return None;
        }
        let tail = after_role[token_len..].trim_start();
        if let Some(paren_tail) = tail.strip_prefix('(') {
            let close_paren = paren_tail.find(')')?;
            if !paren_tail[close_paren + 1..].is_empty() {
                return None;
            }
        } else if let Some(dash_tail) = tail.strip_prefix("- ") {
            if dash_tail.is_empty() && !tail.starts_with("- ") {
                return None;
            }
        } else if !tail.is_empty() {
            return None;
        }
        Some((!role.is_empty()).then(|| role.to_string()))
    } else {
        let token_len = rest
            .bytes()
            .take_while(|b| !b.is_ascii_whitespace())
            .count();
        if token_len == 0 {
            return None;
        }
        let tail = rest[token_len..].trim_start();
        let paren_tail = tail.strip_prefix('(')?;
        let close_paren = paren_tail.find(')')?;
        if !paren_tail[close_paren + 1..].is_empty() {
            return None;
        }
        Some(None)
    }
}

fn parse_handful_inline_entry(input: &str) -> Option<(Option<String>, &str)> {
    let rest = consume_entry_number(input)?;
    if let Some(bracket_rest) = rest.strip_prefix('[') {
        let close = bracket_rest.find(']')?;
        let role = bracket_rest[..close].trim();
        let after_role = bracket_rest[close + 1..].trim_start();
        let token_len = after_role
            .bytes()
            .take_while(|b| !b.is_ascii_whitespace())
            .count();
        if token_len == 0 {
            return None;
        }
        let tail = after_role[token_len..].trim_start();
        let after = if let Some(paren_tail) = tail.strip_prefix('(') {
            let close_paren = paren_tail.find(')')?;
            &paren_tail[close_paren + 1..]
        } else {
            &after_role[token_len..]
        };
        Some(((!role.is_empty()).then(|| role.to_string()), after))
    } else {
        let token_len = rest
            .bytes()
            .take_while(|b| !b.is_ascii_whitespace())
            .count();
        if token_len == 0 {
            return None;
        }
        let tail = rest[token_len..].trim_start();
        let paren_tail = tail.strip_prefix('(')?;
        let close_paren = paren_tail.find(')')?;
        Some((None, &paren_tail[close_paren + 1..]))
    }
}

fn consume_entry_number(input: &str) -> Option<&str> {
    let digit_len = input.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digit_len == 0 {
        return None;
    }
    let after_dot = input[digit_len..].strip_prefix('.')?;
    let trimmed = after_dot.trim_start_matches(|c: char| c.is_whitespace());
    if trimmed.len() == after_dot.len() {
        return None;
    }
    Some(trimmed)
}

#[uniffi::export]
pub fn format_handful_subtitle(item: &InboxItem) -> Option<String> {
    let (count, roles) = if !item.handful_members.is_empty() {
        let count = i32::try_from(item.handful_members.len()).unwrap_or(i32::MAX);
        let roles = item
            .handful_members
            .iter()
            .filter_map(|member| {
                member
                    .role
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
            .collect::<Vec<_>>();
        (count, roles)
    } else {
        let parsed = item
            .text
            .as_deref()
            .and_then(parse_handful_summary)
            .or_else(|| parse_handful_summary(&item.preview_text))?;
        (parsed.count, parsed.roles)
    };
    let count_label = if count == 1 {
        "1 clip".to_string()
    } else {
        format!("{count} clips")
    };
    if roles.is_empty() {
        Some(count_label)
    } else {
        Some(format!("{count_label} · {}", roles.join(", ")))
    }
}

#[uniffi::export]
pub fn is_handful_item(item: &InboxItem) -> bool {
    item.kind.eq_ignore_ascii_case("handful")
        || !item.handful_members.is_empty()
        || parse_handful_summary(&item.preview_text).is_some()
}

#[uniffi::export]
pub fn trim_common_indent(code: &str) -> String {
    if code.is_empty() {
        return String::new();
    }
    let expanded: Vec<String> = code
        .split('\n')
        .map(|line| line.replace('\t', "  "))
        .collect();
    let min_indent = expanded
        .iter()
        .filter(|line| !line.trim().is_empty())
        .map(|line| line.chars().take_while(|&c| c == ' ').count())
        .min()
        .unwrap_or(0);
    if min_indent == 0 {
        return expanded.join("\n");
    }
    expanded
        .into_iter()
        .map(|line| {
            if line.trim().is_empty() {
                String::new()
            } else {
                line.chars().skip(min_indent).collect()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[uniffi::export]
pub fn format_byte_size(bytes: i64) -> String {
    let safe = bytes.max(0);
    if safe < 1_024 {
        format!("{safe} B")
    } else if safe < 1_048_576 {
        let kb = safe as f64 / 1_024.0;
        if kb < 10.0 {
            format!("{} KB", format_trimmed_decimal(kb))
        } else {
            format!("{} KB", kb.round() as i64)
        }
    } else if safe < 1_073_741_824 {
        format!("{} MB", format_trimmed_decimal(safe as f64 / 1_048_576.0))
    } else {
        format!(
            "{} GB",
            format_trimmed_decimal(safe as f64 / 1_073_741_824.0)
        )
    }
}

fn format_trimmed_decimal(value: f64) -> String {
    let formatted = format!("{value:.1}");
    formatted
        .strip_suffix(".0")
        .unwrap_or(&formatted)
        .to_string()
}

#[uniffi::export]
pub fn format_link_display(raw_url: &str) -> Option<FormattedLink> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return None;
    }
    let (had_scheme, without_scheme) =
        if let Some(rest) = strip_prefix_ignore_case(trimmed, "https://") {
            (true, rest)
        } else if let Some(rest) = strip_prefix_ignore_case(trimmed, "http://") {
            (true, rest)
        } else {
            (false, trimmed)
        };
    if without_scheme.is_empty() {
        return None;
    }
    let (host, raw_path) = match without_scheme.find(['/', '?', '#']) {
        Some(idx) => (&without_scheme[..idx], &without_scheme[idx..]),
        None => (without_scheme, ""),
    };
    let host = host.trim();
    if host.is_empty() {
        return None;
    }
    if !had_scheme && !host.contains('.') && strip_prefix_ignore_case(host, "localhost").is_none() {
        return None;
    }
    let path = if raw_path == "/" { "" } else { raw_path };
    Some(FormattedLink {
        host: host.to_string(),
        path: path.to_string(),
    })
}

#[uniffi::export]
pub fn is_safe_text_preview_fallback(item: &InboxItem) -> bool {
    item.kind != "image"
        && item.kind != "file"
        && item.presence == "here"
        && !item.preview_text.is_empty()
        && item.byte_size > 0
        && i64::try_from(item.preview_text.len()).ok() == Some(item.byte_size)
}

#[uniffi::export]
pub fn has_complete_inline_text(item: &InboxItem) -> bool {
    item.kind != "image"
        && item.kind != "file"
        && item.presence == "here"
        && !item.truncated
        && item.text.as_deref().is_some_and(|t| !t.is_empty())
}

#[uniffi::export]
pub fn is_complete_fetched_text(item: &InboxItem) -> bool {
    item.presence == "here"
        && !item.truncated
        && item.text.as_deref().is_some_and(|t| !t.is_empty())
}

#[uniffi::export]
pub fn clip_actions(item: &InboxItem, capabilities: Vec<String>) -> ClipActionPlan {
    let can_handoff = capabilities.iter().any(|c| c == "handoff:offer");
    let can_trigger = capabilities.iter().any(|c| c == "trigger");
    let mut remote_actions = Vec::with_capacity(2);
    if can_handoff {
        remote_actions.push(ClipActionKind::Handoff);
    }
    if can_trigger {
        remote_actions.push(ClipActionKind::AskAgent);
    }

    let pool: Vec<ClipActionKind> = if item.presence != "here" {
        remote_actions
    } else if is_handful_item(item) {
        let mut list = remote_actions;
        list.push(ClipActionKind::CopyList);
        list
    } else {
        let kind_lower = item.kind.to_ascii_lowercase();
        let mut list = match kind_lower.as_str() {
            "link" => vec![
                ClipActionKind::OpenLink,
                ClipActionKind::CopyLink,
                ClipActionKind::ShareText,
            ],
            "image" => vec![ClipActionKind::CopyImage, ClipActionKind::ShareImage],
            "colour" | "color" => {
                let source = item.text.as_deref().unwrap_or(&item.preview_text);
                if parse_colour_clip(source).is_some() {
                    vec![
                        ClipActionKind::CopyHex,
                        ClipActionKind::CopyRgb,
                        ClipActionKind::ShareText,
                    ]
                } else {
                    vec![ClipActionKind::CopyText, ClipActionKind::ShareText]
                }
            }
            "file" => Vec::new(),
            _ => vec![ClipActionKind::CopyText, ClipActionKind::ShareText],
        };
        list.extend(remote_actions);
        list
    };

    let primary = pool.first().copied();
    let secondary = pool.get(1).copied();
    let rows = if pool.len() > 2 {
        pool[2..].to_vec()
    } else {
        Vec::new()
    };
    ClipActionPlan {
        primary,
        secondary,
        rows,
    }
}

#[uniffi::export]
pub fn friendly_host_display(base_url: &str) -> FriendlyHost {
    let trimmed = base_url.trim();
    let host = Url::parse(trimmed)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .filter(|h| !h.trim().is_empty())
        .unwrap_or_else(|| trimmed.to_string());
    let is_literal_or_localhost =
        is_ipv4_literal(&host) || host.contains(':') || host.eq_ignore_ascii_case("localhost");
    let display_name = if is_literal_or_localhost {
        "Your computer".to_string()
    } else {
        host.split('.')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or(&host)
            .to_string()
    };
    FriendlyHost {
        display_name,
        raw_address: host,
    }
}

fn is_ipv4_literal(host: &str) -> bool {
    let parts: Vec<&str> = host.split('.').collect();
    parts.len() == 4
        && parts.iter().all(|part| {
            !part.is_empty() && part.len() <= 3 && part.bytes().all(|b| b.is_ascii_digit())
        })
}

#[uniffi::export]
pub fn friendly_error_message(error: &MobileError, host_label: &str) -> String {
    let target = {
        let trimmed = host_label.trim();
        if trimmed.is_empty() {
            "your computer"
        } else {
            trimmed
        }
    };
    match error {
        MobileError::Unauthorized { .. } => {
            "This phone's pairing is no longer valid. Pair again to reconnect.".to_string()
        }
        MobileError::Forbidden { .. } => {
            "This pairing doesn't have permission for that action.".to_string()
        }
        MobileError::NotFound { .. } => {
            format!("That clip is no longer available on {target}.")
        }
        MobileError::RateLimited { .. } => {
            format!("{target} is busy right now. Try again in a moment.")
        }
        MobileError::ServerError { status, .. } => match status {
            502 => format!(
                "{target} isn't responding behind its proxy (HTTP 502). Check that shelf inbox is running on {target}."
            ),
            503 => {
                format!("{target} is temporarily unavailable (HTTP 503). Try again in a moment.")
            }
            504 => {
                format!("{target} timed out behind its proxy (HTTP 504). Try again in a moment.")
            }
            _ => {
                format!("{target} returned a server error (HTTP {status}). Try again in a moment.")
            }
        },
        MobileError::HttpError { status, detail, .. } => {
            let trimmed = detail.trim();
            if trimmed.is_empty() {
                format!("Can't reach {target} (HTTP {status}). Try again.")
            } else {
                trimmed.to_string()
            }
        }
        MobileError::Network { kind, .. } => match kind {
            NetworkErrorKind::Dns => {
                format!(
                    "Can't reach {target}. Check Tailscale is on for this phone, then try again."
                )
            }
            NetworkErrorKind::Connect => {
                format!(
                    "Can't connect to {target}. Check Shelf is running there and Tailscale is on."
                )
            }
            NetworkErrorKind::Timeout => {
                format!("{target} took too long to respond. Try again.")
            }
            NetworkErrorKind::Tls => {
                format!(
                    "Couldn't verify a secure connection to {target}. Check your phone's date and time, then try again."
                )
            }
            NetworkErrorKind::Other => {
                format!("Can't reach {target}. Check your connection and try again.")
            }
        },
        MobileError::ResponseTooLarge { .. } => {
            format!("{target} returned a response that was too large to open safely.")
        }
        MobileError::InsecureEndpoint { .. } => {
            "HTTPS is required to connect to Shelf.".to_string()
        }
        MobileError::InvalidInput { detail } | MobileError::Parse { detail } => {
            let trimmed = detail.trim();
            if trimmed.is_empty() {
                format!("Can't reach {target}. Try again.")
            } else {
                trimmed.to_string()
            }
        }
        MobileError::Cancelled => "Request cancelled.".to_string(),
    }
}

#[uniffi::export]
pub fn listener_accepts_action(listener: &TriggerListenerInfo, action: &str) -> bool {
    listener.actions.is_empty()
        || listener
            .actions
            .iter()
            .any(|item| item.eq_ignore_ascii_case(action))
}

#[uniffi::export]
pub fn format_trigger_sent_message(
    listeners: Vec<TriggerListenerInfo>,
    count: Option<i32>,
) -> String {
    let mut distinct: Vec<String> = Vec::new();
    for listener in listeners {
        let trimmed = listener.name.trim();
        if !trimmed.is_empty() && !distinct.iter().any(|existing| existing == trimmed) {
            distinct.push(trimmed.to_string());
        }
    }
    match distinct.len() {
        1 => format!("Trigger saved. {} is listening", distinct[0]),
        2 => format!(
            "Trigger saved. {} and {} are listening",
            distinct[0], distinct[1]
        ),
        n if n >= 3 => format!(
            "Trigger saved. {} and {} others are listening",
            distinct[0],
            n - 1
        ),
        _ => match count {
            Some(1) => "Trigger saved. 1 agent is listening".to_string(),
            Some(c) if c > 1 => format!("Trigger saved. {c} agents are listening"),
            _ => "Trigger saved. Listener status unavailable.".to_string(),
        },
    }
}

#[uniffi::export]
pub fn format_agent_listeners_summary(state: ListenerPresenceState) -> String {
    match state {
        ListenerPresenceState::Unknown => "Not checked".to_string(),
        ListenerPresenceState::Unavailable { .. } => "Unavailable".to_string(),
        ListenerPresenceState::Loaded { listeners, stale } => {
            let named: Vec<&TriggerListenerInfo> = listeners
                .iter()
                .filter(|l| !l.name.trim().is_empty())
                .collect();
            let mut distinct_ask: Vec<String> = Vec::new();
            for listener in &named {
                if listener_accepts_action(listener, "ask_agent") {
                    let trimmed = listener.name.trim();
                    if !distinct_ask.iter().any(|existing| existing == trimmed) {
                        distinct_ask.push(trimmed.to_string());
                    }
                }
            }
            let base = if named.is_empty() {
                "None".to_string()
            } else if distinct_ask.is_empty() {
                "Other actions only".to_string()
            } else if distinct_ask.len() == 1 {
                distinct_ask[0].clone()
            } else {
                format!("{} +{}", distinct_ask[0], distinct_ask.len() - 1)
            };
            if stale {
                format!("{base} (offline)")
            } else {
                base
            }
        }
    }
}

#[uniffi::export]
pub fn sanitize_title(raw: Option<String>) -> Option<String> {
    let raw = raw?;
    let cleaned: String = raw
        .chars()
        .filter(|&ch| (ch as u32) >= 0x20 && (ch as u32) != 0x7F)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.chars().take(MAX_TITLE_CHARS).collect())
}

#[uniffi::export]
pub fn kind_notification_label(kind: &str) -> String {
    match kind.to_ascii_lowercase().as_str() {
        "link" => "Link",
        "image" => "Image",
        "code" => "Code",
        "colour" | "color" => "Colour",
        "file" => "File",
        "handful" => "Bundle",
        _ => "Clip",
    }
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{HandfulMember, InboxActor};

    fn sample_item(kind: &str, preview: &str) -> InboxItem {
        InboxItem {
            id: "id-1".to_string(),
            short_id: "id-1".to_string(),
            kind: kind.to_string(),
            title: None,
            preview_text: preview.to_string(),
            text: None,
            truncated: false,
            mime: "text/plain".to_string(),
            byte_size: i64::try_from(preview.len()).unwrap_or(0),
            source_app: Some("Safari".to_string()),
            site: None,
            source_url: None,
            from_device: Some("MacBook".to_string()),
            actor: Some(InboxActor {
                kind: "human".to_string(),
                name: "Alice".to_string(),
            }),
            in_reply_to: None,
            auto_copy_eligible: true,
            is_saved: false,
            has_thumbnail: false,
            presence: "here".to_string(),
            created_at_ms: 1000,
            updated_at_ms: 1000,
            match_source: None,
            score: None,
            handful_members: Vec::new(),
        }
    }

    #[test]
    fn parses_css_colours_with_rrggbbaa_alpha_order() {
        let rrggbbaa = parse_colour_clip("#ff000080").expect("#RRGGBBAA");
        assert_eq!(rrggbbaa.red, 0xFF);
        assert_eq!(rrggbbaa.green, 0x00);
        assert_eq!(rrggbbaa.blue, 0x00);
        assert_eq!(rrggbbaa.alpha, 0x80);
        assert_eq!(rrggbbaa.argb, 0x80FF_0000);
        assert!(rrggbbaa.has_alpha);
        assert_eq!(rrggbbaa.hex_label, "#FF000080");
        assert_eq!(rrggbbaa.rgb_label, "rgba(255, 0, 0, 0.50)");

        let short = parse_colour_clip("#0f0").expect("#RGB");
        assert_eq!(short.hex_label, "#00FF00");
        assert_eq!(short.argb, 0xFF00_FF00);
        assert!(!short.has_alpha);

        let rgba = parse_colour_clip("rgba(10, 20, 30, 50%)").expect("rgba percent");
        assert_eq!(rgba.red, 10);
        assert_eq!(rgba.green, 20);
        assert_eq!(rgba.blue, 30);
        assert_eq!(rgba.alpha, 128);

        let hsl = parse_colour_clip("hsl(0, 100%, 50%)").expect("hsl red");
        assert_eq!(hsl.hex_label, "#FF0000");

        assert!(parse_colour_clip("rgb(1, 2, 3, 0.5)").is_none());
        assert!(parse_colour_clip("rgba(1, 2, 3)").is_none());
        assert!(parse_colour_clip("#12345").is_none());
        assert!(parse_colour_clip("rgb(256, 0, 0)").is_none());
    }

    #[test]
    fn parses_handful_summary_multiline_and_inline() {
        let multi = "Handful: Golden handful (2 items)\n1. [log] 019b5786-a6e (ok)\n2. [note] 019b5786-a6e (missing)\n";
        let parsed = parse_handful_summary(multi).expect("multiline handful");
        assert_eq!(parsed.count, 2);
        assert_eq!(parsed.roles, vec!["log", "note"]);

        let inline = "Handful: Golden handful (2 items) 1. [log] 019b5786-a6e (ok) 2. [note] 019b5786-a6e (missing)";
        let parsed_inline = parse_handful_summary(inline).expect("inline handful");
        assert_eq!(parsed_inline.count, 2);
        assert_eq!(parsed_inline.roles, vec!["log", "note"]);

        let header_only = parse_handful_summary("Handful (1 item)").expect("header only");
        assert_eq!(header_only.count, 1);
        assert!(header_only.roles.is_empty());

        assert!(parse_handful_summary("Handful (2 items) garbage").is_none());

        let paren_title =
            parse_handful_summary("Handful: Draft (v2) (2 items)").expect("parenthesised title");
        assert_eq!(paren_title.count, 2);
        assert!(paren_title.roles.is_empty());

        let paren_multi = parse_handful_summary(
            "Handful: Draft (v2) (2 items)\n1. [log] abc (ok)\n2. [note] def (ok)",
        )
        .expect("parenthesised title with multiline entries");
        assert_eq!(paren_multi.count, 2);
        assert_eq!(paren_multi.roles, vec!["log", "note"]);

        let paren_repeated =
            parse_handful_summary("Handful: (1 item) (2 items)").expect("leading paren title");
        assert_eq!(paren_repeated.count, 2);

        assert!(parse_handful_summary("Handful: Draft (v2)").is_none());
        assert!(parse_handful_summary("Handful: (2 items)").is_none());
        assert!(parse_handful_summary("Handful: Draft (2items)").is_none());
        assert!(parse_handful_summary("Handful: Draft (v2) (2 items)extra").is_none());

        let mut item = sample_item("text", inline);
        assert!(is_handful_item(&item));
        assert_eq!(
            format_handful_subtitle(&item).as_deref(),
            Some("2 clips · log, note")
        );

        item.handful_members.push(HandfulMember {
            item_id: "m1".to_string(),
            short_id: "m1".to_string(),
            role: Some("screenshot".to_string()),
            status: "ok".to_string(),
            item: None,
        });
        assert_eq!(
            format_handful_subtitle(&item).as_deref(),
            Some("1 clip · screenshot")
        );
    }

    #[test]
    fn formats_provenance_age_sizes_links_and_listeners() {
        let mut item = sample_item("text", "hi");
        item.source_app = Some("Agent · Codex".to_string());
        item.actor = Some(InboxActor {
            kind: "agent".to_string(),
            name: "Astra".to_string(),
        });
        let prov = format_provenance(&item, true, Some("Pixel".to_string()));
        assert_eq!(prov.primary, "Astra");
        assert!(prov.is_agent);
        assert_eq!(prov.device_suffix.as_deref(), Some("on MacBook"));
        assert_eq!(
            format_provenance_plain_line(&prov),
            "Astra · Agent · on MacBook"
        );

        assert_eq!(format_age(1000, 1000 + 5_000), "now");
        assert_eq!(format_age(1000, 1000 + 180_000), "3 min");
        assert_eq!(format_age(1000, 1000 + 86_400_000), "1 day");
        assert_eq!(format_byte_size(1_536), "1.5 KB");
        assert_eq!(format_byte_size(10_240), "10 KB");
        assert_eq!(format_byte_size(1_048_576), "1 MB");

        let link = format_link_display("https://example.com/a/b").expect("link");
        assert_eq!(link.host, "example.com");
        assert_eq!(link.path, "/a/b");
        assert!(format_link_display("not a link").is_none());

        assert_eq!(
            trim_common_indent("\tfn main() {\n\t  x();\n\t}"),
            "fn main() {\n  x();\n}"
        );

        let host = friendly_host_display("https://box.example.ts.net:8445");
        assert_eq!(host.display_name, "box");
        assert_eq!(
            friendly_host_display("http://127.0.0.1:8445").display_name,
            "Your computer"
        );

        let listeners = vec![
            TriggerListenerInfo {
                name: "Claude".to_string(),
                actions: Vec::new(),
            },
            TriggerListenerInfo {
                name: "Other".to_string(),
                actions: vec!["summarize".to_string()],
            },
        ];
        assert!(listener_accepts_action(&listeners[0], "ask_agent"));
        assert!(!listener_accepts_action(&listeners[1], "ask_agent"));
        assert_eq!(
            format_agent_listeners_summary(ListenerPresenceState::Loaded {
                listeners: listeners.clone(),
                stale: true
            }),
            "Claude (offline)"
        );
        assert_eq!(
            format_trigger_sent_message(listeners, Some(2)),
            "Trigger saved. Claude and Other are listening"
        );
        assert_eq!(
            format_trigger_sent_message(Vec::new(), Some(1)),
            "Trigger saved. 1 agent is listening"
        );
        assert_eq!(
            format_trigger_sent_message(Vec::new(), None),
            "Trigger saved. Listener status unavailable."
        );
        assert_eq!(
            sanitize_title(Some("  hi\n\tthere  ".to_string())).as_deref(),
            Some("hithere")
        );
        assert_eq!(kind_notification_label("handful"), "Bundle");
    }

    #[test]
    fn plans_clip_actions_by_kind_and_capabilities() {
        let caps = vec!["handoff:offer".to_string(), "trigger".to_string()];
        let colour = sample_item("colour", "#ff0000");
        let plan = clip_actions(&colour, caps);
        assert_eq!(plan.primary, Some(ClipActionKind::CopyHex));
        assert_eq!(plan.secondary, Some(ClipActionKind::CopyRgb));
        assert_eq!(
            plan.rows,
            vec![
                ClipActionKind::ShareText,
                ClipActionKind::Handoff,
                ClipActionKind::AskAgent
            ]
        );

        let mut remote_only = sample_item("text", "hi");
        remote_only.presence = "elsewhere".to_string();
        let remote_plan = clip_actions(&remote_only, vec!["handoff:offer".to_string()]);
        assert_eq!(remote_plan.primary, Some(ClipActionKind::Handoff));
        assert_eq!(remote_plan.secondary, None);
    }

    #[test]
    fn formats_specific_server_errors_with_status_and_hints() {
        let msg_502 = friendly_error_message(
            &MobileError::ServerError {
                status: 502,
                error_code: None,
                detail: "HTTP 502".to_string(),
            },
            "actuallymaybe-linux",
        );
        assert!(msg_502.contains("HTTP 502"));
        assert!(msg_502.contains("shelf inbox"));
        assert!(msg_502.contains("actuallymaybe-linux"));

        let msg_503 = friendly_error_message(
            &MobileError::ServerError {
                status: 503,
                error_code: None,
                detail: String::new(),
            },
            "MacBook",
        );
        assert!(msg_503.contains("HTTP 503"));

        let msg_504 = friendly_error_message(
            &MobileError::ServerError {
                status: 504,
                error_code: None,
                detail: String::new(),
            },
            "MacBook",
        );
        assert!(msg_504.contains("HTTP 504"));

        let msg_500 = friendly_error_message(
            &MobileError::ServerError {
                status: 500,
                error_code: None,
                detail: String::new(),
            },
            "MacBook",
        );
        assert!(msg_500.contains("HTTP 500"));
    }
}
