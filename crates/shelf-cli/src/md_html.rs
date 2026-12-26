#![forbid(unsafe_code)]
//! Zero-dependency Markdown-to-HTML renderer for `shelf put --also-html-from-md`.
//!
//! Security invariants:
//! - Raw HTML tags in Markdown input are never passed through; `&`, `<`, `>`, `"`, and `'` are
//!   always escaped in prose, code, and attribute values.
//! - Links `[label](url)` render as `<a href="...">` only when `url` (trimmed, no ASCII control
//!   characters) starts with `http://`, `https://`, or `mailto:` (case-insensitive). Every other
//!   scheme (`javascript:`, `data:`, `vbscript:`, etc.) renders as escaped plain text.
//! - Fenced code block info strings are ignored so no unescaped class/attribute injection is
//!   possible.

const MAX_BLOCKQUOTE_DEPTH: usize = 8;
const MAX_INLINE_DEPTH: usize = 16;

/// Renders a Markdown document into clean, strictly escaped HTML.
#[must_use]
pub fn markdown_to_html(md: &str) -> String {
    let normalized = md.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();
    let mut out = String::with_capacity(md.len().saturating_add(64));
    render_blocks(&lines, &mut out, 0);
    while out.ends_with('\n') {
        out.pop();
    }
    out
}

fn render_blocks(lines: &[&str], out: &mut String, depth: usize) {
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if line.trim().is_empty() {
            i += 1;
            continue;
        }

        // Fenced code block (``` or ~~~).
        if let Some((fence_char, fence_len)) = parse_fence_open(line) {
            i += 1;
            let mut code = String::new();
            let mut first = true;
            while i < lines.len() {
                if is_fence_close(lines[i], fence_char, fence_len) {
                    i += 1;
                    break;
                }
                if !first {
                    code.push('\n');
                }
                first = false;
                code.push_str(lines[i]);
                i += 1;
            }
            out.push_str("<pre><code>");
            escape_html_into(out, &code);
            out.push_str("</code></pre>\n");
            continue;
        }

        // ATX Heading (# .. ######).
        if let Some((level, content)) = parse_heading(line) {
            out.push_str("<h");
            out.push(char::from(b'0' + level));
            out.push('>');
            render_inline(content, out);
            out.push_str("</h");
            out.push(char::from(b'0' + level));
            out.push_str(">\n");
            i += 1;
            continue;
        }

        // Horizontal rule (---, ***, ___). Must be checked before list items.
        if is_horizontal_rule(line) {
            out.push_str("<hr>\n");
            i += 1;
            continue;
        }

        // Blockquote (> ...).
        if parse_blockquote_line(line).is_some() {
            if depth < MAX_BLOCKQUOTE_DEPTH {
                let mut inner = Vec::new();
                while i < lines.len() {
                    if let Some(rest) = parse_blockquote_line(lines[i]) {
                        inner.push(rest);
                        i += 1;
                    } else {
                        break;
                    }
                }
                out.push_str("<blockquote>");
                let mut inner_html = String::new();
                render_blocks(&inner, &mut inner_html, depth + 1);
                let trimmed = inner_html.trim_end_matches('\n');
                out.push_str(trimmed);
                out.push_str("</blockquote>\n");
            } else {
                out.push_str("<p>");
                render_inline(line, out);
                out.push_str("</p>\n");
                i += 1;
            }
            continue;
        }

        // Simple GFM pipe table.
        if i + 1 < lines.len() && is_table_header_and_delim(line, lines[i + 1]) {
            let headers = split_table_row(line);
            i += 2;
            out.push_str("<table><thead><tr>");
            for cell in &headers {
                out.push_str("<th>");
                render_inline(cell, out);
                out.push_str("</th>");
            }
            out.push_str("</tr></thead>");
            let mut body_rows = Vec::new();
            while i < lines.len() {
                let row = lines[i];
                if row.trim().is_empty() || !row.contains('|') {
                    break;
                }
                body_rows.push(split_table_row(row));
                i += 1;
            }
            if !body_rows.is_empty() {
                out.push_str("<tbody>");
                for row in &body_rows {
                    out.push_str("<tr>");
                    for cell_idx in 0..headers.len() {
                        let cell = row.get(cell_idx).copied().unwrap_or("");
                        out.push_str("<td>");
                        render_inline(cell, out);
                        out.push_str("</td>");
                    }
                    out.push_str("</tr>");
                }
                out.push_str("</tbody>");
            }
            out.push_str("</table>\n");
            continue;
        }

        // Unordered list (- or *).
        if parse_unordered_item(line).is_some() {
            out.push_str("<ul>");
            while i < lines.len() {
                if let Some(item_start) = parse_unordered_item(lines[i]) {
                    let mut item_text = item_start.to_owned();
                    i += 1;
                    while i < lines.len() && is_list_continuation(lines[i]) {
                        item_text.push(' ');
                        item_text.push_str(lines[i].trim());
                        i += 1;
                    }
                    out.push_str("<li>");
                    render_inline(&item_text, out);
                    out.push_str("</li>");
                } else {
                    break;
                }
            }
            out.push_str("</ul>\n");
            continue;
        }

        // Ordered list (1. , 2. , ...).
        if parse_ordered_item(line).is_some() {
            out.push_str("<ol>");
            while i < lines.len() {
                if let Some(item_start) = parse_ordered_item(lines[i]) {
                    let mut item_text = item_start.to_owned();
                    i += 1;
                    while i < lines.len() && is_list_continuation(lines[i]) {
                        item_text.push(' ');
                        item_text.push_str(lines[i].trim());
                        i += 1;
                    }
                    out.push_str("<li>");
                    render_inline(&item_text, out);
                    out.push_str("</li>");
                } else {
                    break;
                }
            }
            out.push_str("</ol>\n");
            continue;
        }

        // Paragraph: collect contiguous lines until a blank line or another block opener.
        let mut para = line.trim().to_owned();
        i += 1;
        while i < lines.len() {
            let next = lines[i];
            if next.trim().is_empty()
                || parse_fence_open(next).is_some()
                || parse_heading(next).is_some()
                || is_horizontal_rule(next)
                || parse_blockquote_line(next).is_some()
                || parse_unordered_item(next).is_some()
                || parse_ordered_item(next).is_some()
                || (i + 1 < lines.len() && is_table_header_and_delim(next, lines[i + 1]))
            {
                break;
            }
            para.push(' ');
            para.push_str(next.trim());
            i += 1;
        }
        out.push_str("<p>");
        render_inline(&para, out);
        out.push_str("</p>\n");
    }
}

fn strip_up_to_three_spaces(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut n = 0;
    while n < 3 && n < bytes.len() && bytes[n] == b' ' {
        n += 1;
    }
    &line[n..]
}

fn parse_fence_open(line: &str) -> Option<(u8, usize)> {
    let s = strip_up_to_three_spaces(line);
    let bytes = s.as_bytes();
    let first = *bytes.first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let count = bytes.iter().take_while(|&&b| b == first).count();
    if count < 3 {
        return None;
    }
    // CommonMark: backtick fence info string cannot contain backticks.
    if first == b'`' && s[count..].contains('`') {
        return None;
    }
    Some((first, count))
}

fn is_fence_close(line: &str, fence_char: u8, open_len: usize) -> bool {
    let s = strip_up_to_three_spaces(line);
    let bytes = s.as_bytes();
    let count = bytes.iter().take_while(|&&b| b == fence_char).count();
    count >= open_len && s[count..].trim().is_empty()
}

fn parse_heading(line: &str) -> Option<(u8, &str)> {
    let s = strip_up_to_three_spaces(line);
    let hashes = s.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let after = &s[hashes..];
    if after.is_empty() {
        return Some((u8::try_from(hashes).ok()?, ""));
    }
    if !after.starts_with(' ') && !after.starts_with('\t') {
        return None;
    }
    let mut content = after.trim();
    // Strip optional closing ATX hash sequence when preceded by whitespace.
    let without_trailing_hashes = content.trim_end_matches('#');
    if without_trailing_hashes.len() < content.len()
        && (without_trailing_hashes.is_empty()
            || without_trailing_hashes.ends_with(' ')
            || without_trailing_hashes.ends_with('\t'))
    {
        content = without_trailing_hashes.trim_end();
    }
    Some((u8::try_from(hashes).ok()?, content))
}

fn is_horizontal_rule(line: &str) -> bool {
    let s = strip_up_to_three_spaces(line).trim_end();
    let mut marker: Option<u8> = None;
    let mut count = 0usize;
    for b in s.bytes() {
        if b == b' ' || b == b'\t' {
            continue;
        }
        if b != b'-' && b != b'*' && b != b'_' {
            return false;
        }
        match marker {
            None => marker = Some(b),
            Some(m) if m != b => return false,
            Some(_) => {}
        }
        count += 1;
    }
    count >= 3
}

fn parse_blockquote_line(line: &str) -> Option<&str> {
    let s = strip_up_to_three_spaces(line);
    let rest = s.strip_prefix('>')?;
    Some(rest.strip_prefix(' ').unwrap_or(rest))
}

fn parse_unordered_item(line: &str) -> Option<&str> {
    let s = strip_up_to_three_spaces(line);
    s.strip_prefix("- ")
        .or_else(|| s.strip_prefix("* "))
        .map(str::trim_end)
}

fn parse_ordered_item(line: &str) -> Option<&str> {
    let s = strip_up_to_three_spaces(line);
    let digits = s.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 || digits > 9 {
        return None;
    }
    let rest = s[digits..].strip_prefix(". ")?;
    Some(rest.trim_end())
}

fn is_list_continuation(line: &str) -> bool {
    !line.trim().is_empty()
        && (line.starts_with("  ") || line.starts_with('\t'))
        && parse_unordered_item(line).is_none()
        && parse_ordered_item(line).is_none()
        && parse_fence_open(line).is_none()
        && parse_heading(line).is_none()
        && !is_horizontal_rule(line)
        && parse_blockquote_line(line).is_none()
}

fn is_table_header_and_delim(header: &str, delim: &str) -> bool {
    if !header.contains('|') || !delim.contains('|') || !delim.contains('-') {
        return false;
    }
    let header_cells = split_table_row(header);
    let delim_cells = split_table_row(delim);
    if header_cells.is_empty() || header_cells.len() != delim_cells.len() {
        return false;
    }
    delim_cells.iter().all(|cell| {
        let mut s = cell.trim();
        if s.is_empty() {
            return false;
        }
        if let Some(rest) = s.strip_prefix(':') {
            s = rest;
        }
        if let Some(rest) = s.strip_suffix(':') {
            s = rest;
        }
        !s.is_empty() && s.bytes().all(|b| b == b'-')
    })
}

fn split_table_row(row: &str) -> Vec<&str> {
    let trimmed = row.trim();
    let trimmed = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let trimmed = if trimmed.ends_with('|') && !trimmed.ends_with("\\|") {
        &trimmed[..trimmed.len() - 1]
    } else {
        trimmed
    };
    let mut cells = Vec::new();
    let mut start = 0;
    let bytes = trimmed.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() && bytes[i + 1] == b'|' {
            i += 2;
            continue;
        }
        if bytes[i] == b'|' {
            cells.push(trimmed[start..i].trim());
            start = i + 1;
        }
        i += 1;
    }
    cells.push(trimmed[start..].trim());
    cells
}

#[derive(Default)]
struct InlineState {
    no_double_star: bool,
    no_single_star: bool,
    no_link: bool,
    /// Bitmask for unmatched backtick run lengths 1..=64.
    unmatched_ticks_small: u64,
    /// Overflow set for unmatched backtick run lengths > 64.
    unmatched_ticks_large: Option<std::collections::HashSet<usize>>,
}

impl InlineState {
    fn is_ticks_unmatched(&self, ticks: usize) -> bool {
        if ticks == 0 {
            return true;
        }
        if ticks <= 64 {
            (self.unmatched_ticks_small & (1u64 << (ticks - 1))) != 0
        } else {
            self.unmatched_ticks_large
                .as_ref()
                .is_some_and(|s| s.contains(&ticks))
        }
    }

    fn mark_ticks_unmatched(&mut self, ticks: usize) {
        if ticks == 0 {
            return;
        }
        if ticks <= 64 {
            self.unmatched_ticks_small |= 1u64 << (ticks - 1);
        } else {
            self.unmatched_ticks_large
                .get_or_insert_with(std::collections::HashSet::new)
                .insert(ticks);
        }
    }
}

enum LinkScan<'a> {
    Matched(&'a str, &'a str, usize),
    NoMatchHere,
    UnmatchedToEof,
}

fn render_inline(input: &str, out: &mut String) {
    let mut state = InlineState::default();
    render_inline_inner(input, out, 0, false, &mut state);
}

fn render_inline_inner(
    input: &str,
    out: &mut String,
    depth: usize,
    in_link: bool,
    state: &mut InlineState,
) {
    if depth >= MAX_INLINE_DEPTH {
        escape_html_into(out, input);
        return;
    }
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        // Backslash escape for common Markdown punctuation.
        if bytes[i] == b'\\' && i + 1 < bytes.len() && b"\\`*_{}[]()#+-.!|~".contains(&bytes[i + 1])
        {
            let ch = input[i + 1..].chars().next().unwrap_or('\\');
            escape_char_into(out, ch);
            i += 1 + ch.len_utf8();
            continue;
        }

        // Inline code span (`...` or ``...``).
        if bytes[i] == b'`' {
            let ticks = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            let content_start = i + ticks;
            if let Some(rel_end) = find_closing_ticks(&input[content_start..], ticks, state) {
                let mut code = &input[content_start..content_start + rel_end];
                if code.len() >= 2
                    && code.starts_with(' ')
                    && code.ends_with(' ')
                    && !code.bytes().all(|b| b == b' ')
                {
                    code = &code[1..code.len() - 1];
                }
                out.push_str("<code>");
                escape_html_into(out, code);
                out.push_str("</code>");
                i = content_start + rel_end + ticks;
                continue;
            }
            for _ in 0..ticks {
                out.push('`');
            }
            i += ticks;
            continue;
        }

        // Link [label](url) with strict scheme allowlist. Never nest links inside links.
        if bytes[i] == b'[' && !in_link && !state.no_link {
            match parse_link(&input[i..], state) {
                LinkScan::Matched(label, url, next_i) => {
                    if let Some(safe_url) = safe_link_url(url) {
                        out.push_str("<a href=\"");
                        escape_html_into(out, safe_url);
                        out.push_str("\">");
                        let mut inner_state = InlineState::default();
                        render_inline_inner(label, out, depth + 1, true, &mut inner_state);
                        out.push_str("</a>");
                    } else {
                        // Unsafe scheme: render verbatim as escaped plain text, never as <a>.
                        escape_html_into(out, &input[i..i + next_i]);
                    }
                    i += next_i;
                    continue;
                }
                LinkScan::UnmatchedToEof => {
                    state.no_link = true;
                }
                LinkScan::NoMatchHere => {}
            }
        }

        // Strong emphasis **...**.
        if bytes[i] == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            if !state.no_double_star
                && bytes.get(i + 2).is_some_and(|b| !b.is_ascii_whitespace())
                && let Some(rel_end) = find_closing_delim(&input[i + 2..], "**", state)
                && rel_end > 0
            {
                let inner = &input[i + 2..i + 2 + rel_end];
                out.push_str("<strong>");
                let mut inner_state = InlineState::default();
                render_inline_inner(inner, out, depth + 1, in_link, &mut inner_state);
                out.push_str("</strong>");
                i += 2 + rel_end + 2;
                continue;
            }
            out.push_str("**");
            i += 2;
            continue;
        }

        // Emphasis *...*.
        if bytes[i] == b'*' {
            if !state.no_single_star
                && bytes.get(i + 1).is_some_and(|b| !b.is_ascii_whitespace())
                && let Some(rel_end) = find_closing_single_star(&input[i + 1..], state)
                && rel_end > 0
            {
                let inner = &input[i + 1..i + 1 + rel_end];
                out.push_str("<em>");
                let mut inner_state = InlineState::default();
                render_inline_inner(inner, out, depth + 1, in_link, &mut inner_state);
                out.push_str("</em>");
                i += 1 + rel_end + 1;
                continue;
            }
            out.push('*');
            i += 1;
            continue;
        }

        let Some(ch) = input[i..].chars().next() else {
            break;
        };
        escape_char_into(out, ch);
        i += ch.len_utf8();
    }
}

fn find_closing_ticks(s: &str, ticks: usize, state: &mut InlineState) -> Option<usize> {
    if state.is_ticks_unmatched(ticks) {
        return None;
    }
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let run = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            if run == ticks {
                return Some(i);
            }
            i += run;
        } else {
            i += 1;
        }
    }
    state.mark_ticks_unmatched(ticks);
    None
}

fn skip_backslash_escape(s: &str, i: usize) -> usize {
    if let Some(ch) = s[i + 1..].chars().next() {
        i + 1 + ch.len_utf8()
    } else {
        s.len()
    }
}

fn find_closing_delim(s: &str, delim: &str, state: &mut InlineState) -> Option<usize> {
    if delim == "**" && state.no_double_star {
        return None;
    }
    let bytes = s.as_bytes();
    let dbytes = delim.as_bytes();
    let mut i = 0;
    while i + dbytes.len() <= bytes.len() {
        if bytes[i] == b'\\' {
            i = skip_backslash_escape(s, i);
            continue;
        }
        if bytes[i] == b'`' {
            let ticks = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            if let Some(rel) = find_closing_ticks(&s[i + ticks..], ticks, state) {
                i = i + ticks + rel + ticks;
                continue;
            }
            i += ticks;
            continue;
        }
        if bytes[i..].starts_with(dbytes) {
            let run = if delim == "**" {
                bytes[i..].iter().take_while(|&&b| b == b'*').count()
            } else {
                dbytes.len()
            };
            if i > 0 && !bytes[i - 1].is_ascii_whitespace() {
                return Some(i + run - dbytes.len());
            }
            i += run;
            continue;
        }
        i += 1;
    }
    if delim == "**" {
        state.no_double_star = true;
    }
    None
}

fn find_closing_single_star(s: &str, state: &mut InlineState) -> Option<usize> {
    if state.no_single_star {
        return None;
    }
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i = skip_backslash_escape(s, i);
            continue;
        }
        if bytes[i] == b'`' {
            let ticks = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            if let Some(rel) = find_closing_ticks(&s[i + ticks..], ticks, state) {
                i = i + ticks + rel + ticks;
                continue;
            }
            i += ticks;
            continue;
        }
        if bytes[i] == b'*' {
            // Skip **...** spans inside *...*.
            if i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                if !state.no_double_star
                    && bytes.get(i + 2).is_some_and(|b| !b.is_ascii_whitespace())
                    && let Some(rel) = find_closing_delim(&s[i + 2..], "**", state)
                {
                    i = i + 2 + rel + 2;
                    continue;
                }
                i += 2;
                continue;
            }
            if i > 0 && !bytes[i - 1].is_ascii_whitespace() {
                return Some(i);
            }
        }
        i += 1;
    }
    state.no_single_star = true;
    None
}

fn parse_link<'a>(s: &'a str, state: &mut InlineState) -> LinkScan<'a> {
    let bytes = s.as_bytes();
    if bytes.first() != Some(&b'[') {
        return LinkScan::NoMatchHere;
    }
    let mut i = 1;
    let mut bracket_depth = 1usize;
    let mut close_bracket = None;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i = skip_backslash_escape(s, i);
            continue;
        }
        if bytes[i] == b'`' {
            let ticks = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            if let Some(rel) = find_closing_ticks(&s[i + ticks..], ticks, state) {
                i = i + ticks + rel + ticks;
                continue;
            }
            i += ticks;
            continue;
        }
        match bytes[i] {
            b'[' => bracket_depth += 1,
            b']' => {
                bracket_depth -= 1;
                if bracket_depth == 0 {
                    close_bracket = Some(i);
                    break;
                }
            }
            _ => {}
        }
        i += 1;
    }
    let Some(close_bracket) = close_bracket else {
        return LinkScan::UnmatchedToEof;
    };
    if bytes.get(close_bracket + 1) != Some(&b'(') {
        return LinkScan::NoMatchHere;
    }
    let url_start = close_bracket + 2;
    let mut j = url_start;
    let mut paren_depth = 1usize;
    while j < bytes.len() {
        match bytes[j] {
            b'(' => paren_depth += 1,
            b')' => {
                paren_depth -= 1;
                if paren_depth == 0 {
                    return LinkScan::Matched(&s[1..close_bracket], &s[url_start..j], j + 1);
                }
            }
            _ => {}
        }
        j += 1;
    }
    LinkScan::UnmatchedToEof
}

fn safe_link_url(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("mailto:")
    {
        Some(trimmed)
    } else {
        None
    }
}

fn escape_char_into(out: &mut String, ch: char) {
    match ch {
        '&' => out.push_str("&amp;"),
        '<' => out.push_str("&lt;"),
        '>' => out.push_str("&gt;"),
        '"' => out.push_str("&quot;"),
        '\'' => out.push_str("&#39;"),
        _ => out.push(ch),
    }
}

fn escape_html_into(out: &mut String, s: &str) {
    for ch in s.chars() {
        escape_char_into(out, ch);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_headings_paragraphs_and_hr() {
        let md = "# Title\n\nHello world\nsecond line\n\n---\n\n### Sub ###";
        let html = markdown_to_html(md);
        assert_eq!(
            html,
            "<h1>Title</h1>\n<p>Hello world second line</p>\n<hr>\n<h3>Sub</h3>"
        );
    }

    #[test]
    fn renders_lists_and_blockquotes() {
        let md = "- one\n- two\n\n1. first\n2. second\n\n> quoted\n> line";
        let html = markdown_to_html(md);
        assert_eq!(
            html,
            "<ul><li>one</li><li>two</li></ul>\n<ol><li>first</li><li>second</li></ol>\n<blockquote><p>quoted line</p></blockquote>"
        );
    }

    #[test]
    fn renders_fenced_code_without_info_string_injection() {
        let md = "```rust\" onclick=\"alert(1)\nfn main() { println!(\"<hi>\"); }\n```";
        let html = markdown_to_html(md);
        assert_eq!(
            html,
            "<pre><code>fn main() { println!(&quot;&lt;hi&gt;&quot;); }</code></pre>"
        );
        assert!(!html.contains("onclick"));
    }

    #[test]
    fn renders_pipe_tables() {
        let md = "| Name | Value |\n| --- | ---: |\n| a | <1> |\n| b | 2 |";
        let html = markdown_to_html(md);
        assert_eq!(
            html,
            "<table><thead><tr><th>Name</th><th>Value</th></tr></thead><tbody><tr><td>a</td><td>&lt;1&gt;</td></tr><tr><td>b</td><td>2</td></tr></tbody></table>"
        );
    }

    #[test]
    fn renders_inline_formatting_and_safe_links() {
        let md = "Use `x < y`, **bold**, *italic*, [docs](https://example.com/?a=1&b=2) and [mail](mailto:a@b.ie).";
        let html = markdown_to_html(md);
        assert_eq!(
            html,
            "<p>Use <code>x &lt; y</code>, <strong>bold</strong>, <em>italic</em>, <a href=\"https://example.com/?a=1&amp;b=2\">docs</a> and <a href=\"mailto:a@b.ie\">mail</a>.</p>"
        );
    }

    #[test]
    fn escapes_raw_html_and_blocks_unsafe_link_schemes() {
        let md = "<script>alert('xss')</script>\n\n[a](javascript:alert(1)) [b](  JaVaScRiPt:alert(1)) [c](java\tscript:alert(1)) [d](data:text/html,<script>1</script>) [e](vbscript:msgbox(1))";
        let html = markdown_to_html(md);
        assert!(!html.contains("<script"));
        assert!(!html.contains("<a "));
        assert!(html.contains("&lt;script&gt;alert(&#39;xss&#39;)&lt;/script&gt;"));
        assert!(html.contains("[a](javascript:alert(1))"));
        assert!(html.contains("[b](  JaVaScRiPt:alert(1))"));
        assert!(html.contains("[d](data:text/html,&lt;script&gt;1&lt;/script&gt;)"));
        assert!(html.contains("[e](vbscript:msgbox(1))"));
    }

    #[test]
    fn handles_nested_formatting_and_unmatched_markers() {
        let md = "Say **very *good*** and 2 * 3 and `a **b**`";
        let html = markdown_to_html(md);
        assert_eq!(
            html,
            "<p>Say <strong>very <em>good</em></strong> and 2 * 3 and <code>a **b**</code></p>"
        );
    }

    #[test]
    fn caps_deeply_nested_blockquotes() {
        let md = format!("{} leaf", ">".repeat(32));
        let html = markdown_to_html(&md);
        assert!(html.contains("leaf"));
        assert!(html.starts_with("<blockquote>"));
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test: verifies linear runtime bound on pathological markdown"
    )]
    fn pathological_cubic_star_input_renders_fast() {
        let md = format!("{}{}", "*a ".repeat(2_000), "**a ".repeat(2_000));
        let start = std::time::Instant::now();
        let html = markdown_to_html(&md);
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "render took too long: {:?}",
            start.elapsed()
        );
        assert!(html.starts_with("<p>"));
        assert!(html.ends_with("</p>"));
    }

    #[test]
    fn deep_nested_links_never_overflow_or_nest_anchors() {
        let md = format!("{}x{}", "[".repeat(5_000), "](https://a.b)".repeat(5_000));
        let html = markdown_to_html(&md);
        assert_eq!(html.matches("<a ").count(), 1);
        assert_eq!(html.matches("</a>").count(), 1);
        assert!(html.contains('x'));
    }

    #[test]
    fn alternating_deep_emphasis_caps_at_max_inline_depth() {
        let md = format!("{}leaf{}", "*a**b".repeat(120), "b**a*".repeat(120));
        let html = markdown_to_html(&md);
        assert!(html.contains("leaf"));
        let mut depth = 0usize;
        let mut max_depth = 0usize;
        let mut rest = html.as_str();
        while let Some(pos) = rest.find('<') {
            rest = &rest[pos..];
            if rest.starts_with("<strong>") || rest.starts_with("<em>") {
                depth += 1;
                max_depth = max_depth.max(depth);
            } else if rest.starts_with("</strong>") || rest.starts_with("</em>") {
                depth = depth.saturating_sub(1);
            }
            rest = &rest[1..];
        }
        assert!(
            max_depth <= MAX_INLINE_DEPTH,
            "inline nesting {max_depth} exceeded MAX_INLINE_DEPTH ({MAX_INLINE_DEPTH})"
        );
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test: verifies linear runtime bound on pathological markdown"
    )]
    fn unmatched_backticks_and_open_brackets_stay_linear() {
        let mut md = String::new();
        for n in 1..=80 {
            md.push_str(&"`".repeat(n));
            md.push(' ');
        }
        md.push_str(&"[open ".repeat(2_000));
        let start = std::time::Instant::now();
        let html = markdown_to_html(&md);
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "render took too long: {:?}",
            start.elapsed()
        );
        assert!(html.contains("[open"));
        assert!(!html.contains("<a "));
    }
}
