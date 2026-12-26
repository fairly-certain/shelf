//! Strict linear-time parsers for `POST /clip` submissions: `text/plain`, raw images,
//! JSON single/batch/handful payloads, and RFC-2046 `multipart/form-data`.

use std::collections::HashSet;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use http::StatusCode;
use serde::Deserialize;
use shelf_protocol::formats::{SOURCE_URL_UTI, mime_to_uti};
use shelf_protocol::{MAX_HANDFUL_MEMBERS, validate_handful_role};
use shelf_store::RawRepresentation;
use url::Url;

use crate::content::PLAIN_TEXT;

use super::{
    MAX_BATCH_ITEMS, MAX_MEDIA_BODY_BYTES, MAX_MULTIPART_FIELD_BYTES, MAX_MULTIPART_HEADER_BYTES,
    MAX_MULTIPART_PARTS, MAX_TEXT_BODY_BYTES, MAX_TITLE_CHARS, MAX_URL_BYTES,
};

pub(super) enum ClipSubmission {
    Single(ParsedClip),
    Batch {
        clips: Vec<ParsedClip>,
        handful: bool,
        title: Option<String>,
        save: bool,
        idempotency_key: Option<String>,
    },
}

pub(super) struct ParsedClip {
    pub(super) representations: Vec<RawRepresentation>,
    pub(super) title: Option<String>,
    pub(super) save: bool,
    pub(super) role: Option<String>,
    pub(super) idempotency_key: Option<String>,
}

impl ParsedClip {
    pub(super) fn digest(&self) -> [u8; 32] {
        let mut hasher = blake3::Hasher::new();
        for rep in &self.representations {
            hasher.update(rep.uti.as_bytes());
            hasher.update(&[0]);
            hasher.update(&(rep.bytes.len() as u64).to_le_bytes());
            hasher.update(&rep.bytes);
        }
        hasher.update(&[1]);
        if let Some(ref title) = self.title {
            hasher.update(title.as_bytes());
        }
        hasher.update(&[u8::from(self.save)]);
        *hasher.finalize().as_bytes()
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct JsonClipInput {
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    base64: Option<String>,
    #[serde(default)]
    mime: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    save: bool,
    #[serde(default)]
    idempotency_key: Option<String>,
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    handful: bool,
    #[serde(default)]
    items: Option<Vec<JsonClipInput>>,
}

pub(super) fn parse_clip_submission(
    raw_content_type: &str,
    media_type: &str,
    body: &[u8],
    header_title: Option<String>,
    header_url: Option<String>,
    header_save: bool,
    header_idem: Option<String>,
) -> Result<ClipSubmission, (StatusCode, String)> {
    match media_type {
        "text/plain" | "" => {
            let text = std::str::from_utf8(body).map_err(|_| {
                (
                    StatusCode::BAD_REQUEST,
                    "text/plain body must be valid UTF-8".to_owned(),
                )
            })?;
            let title = clean_optional_title(header_title)?;
            let url = clean_optional_url(header_url)?;
            let idem = clean_optional_idempotency(header_idem)?;
            let mut reps = vec![RawRepresentation {
                uti: PLAIN_TEXT.to_owned(),
                bytes: text.as_bytes().to_vec(),
            }];
            if let Some(u) = url {
                reps.push(RawRepresentation {
                    uti: SOURCE_URL_UTI.to_owned(),
                    bytes: u.into_bytes(),
                });
            }
            Ok(ClipSubmission::Single(ParsedClip {
                representations: reps,
                title,
                save: header_save,
                role: None,
                idempotency_key: idem,
            }))
        }
        "image/png" | "image/jpeg" | "image/webp" | "image/gif" => {
            if !matches_image_magic(media_type, body) {
                return Err((
                    StatusCode::BAD_REQUEST,
                    format!("image bytes do not match declared {media_type} header"),
                ));
            }
            let uti = mime_to_uti(media_type).ok_or_else(|| {
                (
                    StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    format!("unsupported image type: {media_type}"),
                )
            })?;
            let title = clean_optional_title(header_title)?;
            let url = clean_optional_url(header_url)?;
            let idem = clean_optional_idempotency(header_idem)?;
            let mut reps = vec![RawRepresentation {
                uti: uti.to_owned(),
                bytes: body.to_vec(),
            }];
            if let Some(u) = url {
                reps.push(RawRepresentation {
                    uti: SOURCE_URL_UTI.to_owned(),
                    bytes: u.into_bytes(),
                });
            }
            Ok(ClipSubmission::Single(ParsedClip {
                representations: reps,
                title,
                save: header_save,
                role: None,
                idempotency_key: idem,
            }))
        }
        "multipart/form-data" => {
            let boundary = extract_multipart_boundary(raw_content_type)?;
            let clip = parse_multipart_clip(
                &boundary,
                body,
                header_title,
                header_url,
                header_save,
                header_idem,
            )?;
            Ok(ClipSubmission::Single(clip))
        }
        "application/json" => {
            let input: JsonClipInput = serde_json::from_slice(body)
                .map_err(|e| (StatusCode::BAD_REQUEST, format!("invalid JSON body: {e}")))?;
            if let Some(batch) = input.items {
                if input.text.is_some() || input.base64.is_some() {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        "provide either top-level items[] batch or text/base64, not both"
                            .to_owned(),
                    ));
                }
                if batch.is_empty() {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        "items batch must contain at least one clip".to_owned(),
                    ));
                }
                let max_items = if input.handful {
                    MAX_BATCH_ITEMS.min(MAX_HANDFUL_MEMBERS)
                } else {
                    MAX_BATCH_ITEMS
                };
                if batch.len() > max_items {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        format!("items batch exceeds maximum of {max_items} clips"),
                    ));
                }
                let batch_title = if input.handful {
                    clean_optional_title(input.title.or(header_title))?
                } else {
                    None
                };
                let batch_idem = clean_optional_idempotency(input.idempotency_key.or(header_idem))?;
                let batch_save = input.save || header_save;
                let mut parsed = Vec::with_capacity(batch.len());
                let mut seen_item_idems: HashSet<String> = HashSet::with_capacity(batch.len());
                for item in batch {
                    if item.items.is_some() {
                        return Err((
                            StatusCode::BAD_REQUEST,
                            "nested items[] batches are not allowed".to_owned(),
                        ));
                    }
                    if item.handful {
                        return Err((
                            StatusCode::BAD_REQUEST,
                            "nested handful flags are not allowed".to_owned(),
                        ));
                    }
                    let parsed_item = parse_json_clip_item(item, None, None, batch_save, None)?;
                    if let Some(ref item_key) = parsed_item.idempotency_key
                        && !seen_item_idems.insert(item_key.clone())
                    {
                        return Err((
                            StatusCode::BAD_REQUEST,
                            format!("duplicate idempotency_key {item_key:?} within batch"),
                        ));
                    }
                    parsed.push(parsed_item);
                }
                return Ok(ClipSubmission::Batch {
                    clips: parsed,
                    handful: input.handful,
                    title: batch_title,
                    save: batch_save,
                    idempotency_key: batch_idem,
                });
            }
            if input.handful {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "handful requires an items[] batch".to_owned(),
                ));
            }
            Ok(ClipSubmission::Single(parse_json_clip_item(
                input,
                header_title,
                header_url,
                header_save,
                header_idem,
            )?))
        }
        other => Err((
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            format!("unsupported Content-Type: {other}"),
        )),
    }
}

fn parse_json_clip_item(
    input: JsonClipInput,
    header_title: Option<String>,
    header_url: Option<String>,
    header_save: bool,
    header_idem: Option<String>,
) -> Result<ParsedClip, (StatusCode, String)> {
    let title = clean_optional_title(input.title.or(header_title))?;
    let url = clean_optional_url(input.url.or(header_url))?;
    let idem = clean_optional_idempotency(input.idempotency_key.or(header_idem))?;
    let role = input
        .role
        .as_deref()
        .map(validate_handful_role)
        .transpose()
        .map_err(|msg| (StatusCode::BAD_REQUEST, msg))?;
    let save = input.save || header_save;
    let mut reps = match (input.text, input.base64) {
        (Some(text), None) => {
            if text.is_empty() {
                return Err((StatusCode::BAD_REQUEST, "text must not be empty".to_owned()));
            }
            if text.len() > MAX_TEXT_BODY_BYTES {
                return Err((
                    StatusCode::PAYLOAD_TOO_LARGE,
                    format!("text exceeds {MAX_TEXT_BODY_BYTES} byte limit"),
                ));
            }
            vec![RawRepresentation {
                uti: PLAIN_TEXT.to_owned(),
                bytes: text.into_bytes(),
            }]
        }
        (None, Some(b64)) => {
            let mime = input
                .mime
                .as_deref()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            if !matches!(
                mime.as_str(),
                "image/png" | "image/jpeg" | "image/webp" | "image/gif" | "text/plain"
            ) {
                return Err((
                    StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    "base64 clip requires mime of image/png, image/jpeg, image/webp, image/gif, or text/plain".to_owned(),
                ));
            }
            let max_decoded = if mime == "text/plain" {
                MAX_TEXT_BODY_BYTES
            } else {
                MAX_MEDIA_BODY_BYTES
            };
            let trimmed_b64 = b64.trim();
            let max_encoded = max_decoded.div_ceil(3) * 4;
            if trimmed_b64.len() > max_encoded {
                return Err((
                    StatusCode::PAYLOAD_TOO_LARGE,
                    format!("base64 payload exceeds {max_decoded} decoded byte limit"),
                ));
            }
            let decoded = BASE64_STANDARD.decode(trimmed_b64).map_err(|_| {
                (
                    StatusCode::BAD_REQUEST,
                    "base64 payload is not valid base64".to_owned(),
                )
            })?;
            if decoded.is_empty() {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "decoded base64 payload must not be empty".to_owned(),
                ));
            }
            if decoded.len() > max_decoded {
                return Err((
                    StatusCode::PAYLOAD_TOO_LARGE,
                    format!("decoded payload exceeds {max_decoded} byte limit"),
                ));
            }
            if mime == "text/plain" {
                if std::str::from_utf8(&decoded).is_err() {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        "base64 text/plain payload must be valid UTF-8".to_owned(),
                    ));
                }
            } else if !matches_image_magic(&mime, &decoded) {
                return Err((
                    StatusCode::BAD_REQUEST,
                    format!("decoded bytes do not match declared {mime} header"),
                ));
            }
            let uti = mime_to_uti(&mime).unwrap_or(PLAIN_TEXT);
            vec![RawRepresentation {
                uti: uti.to_owned(),
                bytes: decoded,
            }]
        }
        (Some(_), Some(_)) => {
            return Err((
                StatusCode::BAD_REQUEST,
                "provide either text or base64, not both".to_owned(),
            ));
        }
        (None, None) => {
            return Err((
                StatusCode::BAD_REQUEST,
                "JSON body requires either text or base64".to_owned(),
            ));
        }
    };
    if let Some(u) = url {
        reps.push(RawRepresentation {
            uti: SOURCE_URL_UTI.to_owned(),
            bytes: u.into_bytes(),
        });
    }
    Ok(ParsedClip {
        representations: reps,
        title,
        save,
        role,
        idempotency_key: idem,
    })
}

/// Splits an RFC-2045/2046 semicolon-delimited header value into `(name, raw_value)`
/// parameters while respecting double-quoted strings and backslash escapes.
fn split_header_params(input: &str) -> Vec<(&str, String)> {
    let bytes = input.as_bytes();
    let mut segments: Vec<&str> = Vec::new();
    let mut start = 0usize;
    let mut in_quotes = false;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_quotes && b == b'\\' {
            escaped = true;
            continue;
        }
        if b == b'"' {
            in_quotes = !in_quotes;
        } else if b == b';' && !in_quotes {
            segments.push(&input[start..i]);
            start = i + 1;
        }
    }
    segments.push(&input[start..]);

    let mut out = Vec::new();
    for seg in segments.into_iter().skip(1) {
        let Some((pk, pv)) = seg.split_once('=') else {
            continue;
        };
        let key = pk.trim();
        let val = pv.trim();
        let unquoted = if val.starts_with('"') {
            if val.len() < 2 || !val.ends_with('"') {
                // Unbalanced quote: preserve raw slice so validators reject it explicitly.
                val.to_owned()
            } else {
                let inner = &val[1..val.len() - 1];
                let mut decoded = String::with_capacity(inner.len());
                let mut esc = false;
                let mut valid = true;
                for ch in inner.chars() {
                    if esc {
                        decoded.push(ch);
                        esc = false;
                    } else if ch == '\\' {
                        esc = true;
                    } else if ch == '"' {
                        valid = false;
                        break;
                    } else {
                        decoded.push(ch);
                    }
                }
                if !valid || esc {
                    val.to_owned()
                } else {
                    decoded
                }
            }
        } else {
            val.to_owned()
        };
        out.push((key, unquoted));
    }
    out
}

pub(super) fn extract_multipart_boundary(
    content_type: &str,
) -> Result<String, (StatusCode, String)> {
    // Re-scan raw parameter segment so we enforce balanced quotes strictly on `boundary`.
    let bytes = content_type.as_bytes();
    let mut start = 0usize;
    let mut in_quotes = false;
    let mut escaped = false;
    let mut segments = Vec::new();
    for (i, &b) in bytes.iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_quotes && b == b'\\' {
            escaped = true;
            continue;
        }
        if b == b'"' {
            in_quotes = !in_quotes;
        } else if b == b';' && !in_quotes {
            segments.push(&content_type[start..i]);
            start = i + 1;
        }
    }
    segments.push(&content_type[start..]);

    for param in segments.into_iter().skip(1) {
        let Some((k, v)) = param.split_once('=') else {
            continue;
        };
        if !k.trim().eq_ignore_ascii_case("boundary") {
            continue;
        }
        let val = v.trim();
        let unquoted = if val.starts_with('"') {
            let Some(inner) = val.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "unbalanced quotes in multipart/form-data boundary parameter".to_owned(),
                ));
            };
            if inner.is_empty()
                || inner.len() > 200
                || inner.ends_with(' ')
                || inner
                    .bytes()
                    .any(|b| b == b'"' || !(0x20..=0x7E).contains(&b))
            {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "invalid multipart/form-data boundary parameter".to_owned(),
                ));
            }
            inner
        } else {
            if val.is_empty()
                || val.len() > 200
                || val
                    .bytes()
                    .any(|b| b == b'"' || !(0x21..=0x7E).contains(&b))
            {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "invalid multipart/form-data boundary parameter".to_owned(),
                ));
            }
            val
        };
        return Ok(unquoted.to_owned());
    }
    Err((
        StatusCode::BAD_REQUEST,
        "multipart/form-data Content-Type is missing boundary parameter".to_owned(),
    ))
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Consumes optional RFC-2046 transport padding (`SP` / `HTAB`) followed by CRLF or LF.
fn consume_boundary_eol(body: &[u8], pos: usize) -> Option<(usize, bool)> {
    let mut i = pos;
    if body[i..].starts_with(b"--") {
        return Some((i + 2, true));
    }
    while i < body.len() && matches!(body[i], b' ' | b'\t') {
        i += 1;
    }
    if body[i..].starts_with(b"\r\n") {
        Some((i + 2, false))
    } else if body[i..].starts_with(b"\n") {
        Some((i + 1, false))
    } else {
        None
    }
}

/// Finds the next RFC-2046 line-anchored delimiter (`\r\n--<boundary>` or `\n--<boundary>`)
/// followed by `--` or optional LWSP + EOL. Never matches mid-line occurrences inside part data.
fn find_next_line_boundary(body: &[u8], start: usize, delim: &[u8]) -> Option<(usize, usize)> {
    let mut pos = start;
    while pos < body.len() {
        let nl_rel = body[pos..].iter().position(|&b| b == b'\n')?;
        let nl_abs = pos + nl_rel;
        let line_end = if nl_abs > start && body[nl_abs - 1] == b'\r' {
            nl_abs - 1
        } else {
            nl_abs
        };
        let after_nl = nl_abs + 1;
        if body[after_nl..].starts_with(delim) {
            let after_delim = after_nl + delim.len();
            if consume_boundary_eol(body, after_delim).is_some() {
                return Some((line_end, after_delim));
            }
        }
        pos = after_nl;
    }
    None
}

fn find_header_separator(part_bytes: &[u8]) -> Option<(usize, usize)> {
    let scan_len = part_bytes.len().min(MAX_MULTIPART_HEADER_BYTES);
    let prefix = &part_bytes[..scan_len];
    let crlf = find_bytes(prefix, b"\r\n\r\n").map(|p| (p, 4));
    let lf = find_bytes(prefix, b"\n\n").map(|p| (p, 2));
    match (crlf, lf) {
        (Some(a), Some(b)) => Some(if a.0 <= b.0 { a } else { b }),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

pub(super) fn parse_disposition_name(headers: &str) -> Option<String> {
    for line in headers.lines() {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        if !k.trim().eq_ignore_ascii_case("content-disposition") {
            continue;
        }
        for (pk, pv) in split_header_params(v) {
            if pk.eq_ignore_ascii_case("name") {
                return Some(pv);
            }
        }
    }
    None
}

fn parse_part_content_type(headers: &str) -> Option<String> {
    for line in headers.lines() {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        if k.trim().eq_ignore_ascii_case("content-type") {
            return Some(
                v.split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase(),
            );
        }
    }
    None
}

fn sniff_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"\xFF\xD8\xFF") {
        Some("image/jpeg")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else {
        None
    }
}

pub(super) fn parse_multipart_clip(
    boundary: &str,
    body: &[u8],
    header_title: Option<String>,
    header_url: Option<String>,
    header_save: bool,
    header_idem: Option<String>,
) -> Result<ParsedClip, (StatusCode, String)> {
    let delim = format!("--{boundary}").into_bytes();
    if !body.starts_with(&delim) {
        return Err((
            StatusCode::BAD_REQUEST,
            "malformed multipart/form-data body (missing start boundary at offset 0)".to_owned(),
        ));
    }
    let mut cursor = delim.len();

    let mut title_field: Option<String> = None;
    let mut text_field: Option<String> = None;
    let mut url_field: Option<String> = None;
    let mut save_field = false;
    let mut idem_field: Option<String> = None;
    let mut media_part: Option<(String, Vec<u8>)> = None;
    let mut parts_seen = 0usize;

    loop {
        let Some((next_cursor, is_final)) = consume_boundary_eol(body, cursor) else {
            return Err((
                StatusCode::BAD_REQUEST,
                "malformed multipart/form-data boundary terminator".to_owned(),
            ));
        };
        if is_final {
            break;
        }
        cursor = next_cursor;

        let (part_end, after_delim) =
            find_next_line_boundary(body, cursor, &delim).ok_or_else(|| {
                (
                    StatusCode::BAD_REQUEST,
                    "malformed multipart/form-data body (unterminated part)".to_owned(),
                )
            })?;
        let part_bytes = &body[cursor..part_end];
        cursor = after_delim;

        parts_seen += 1;
        if parts_seen > MAX_MULTIPART_PARTS {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("multipart body exceeds {MAX_MULTIPART_PARTS} parts"),
            ));
        }

        let Some((sep_pos, sep_len)) = find_header_separator(part_bytes) else {
            return Err((
                StatusCode::BAD_REQUEST,
                "malformed multipart part (missing header separator)".to_owned(),
            ));
        };
        let hdr_bytes = &part_bytes[..sep_pos];
        let content = &part_bytes[sep_pos + sep_len..];

        let hdr_str = std::str::from_utf8(hdr_bytes).map_err(|_| {
            (
                StatusCode::BAD_REQUEST,
                "multipart part headers must be valid UTF-8".to_owned(),
            )
        })?;
        let Some(field_name) = parse_disposition_name(hdr_str) else {
            continue;
        };

        match field_name.as_str() {
            "media" => {
                if media_part.is_some() {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        "only one media part is allowed per multipart upload".to_owned(),
                    ));
                }
                if content.is_empty() {
                    continue;
                }
                if content.len() > MAX_MEDIA_BODY_BYTES {
                    return Err((
                        StatusCode::PAYLOAD_TOO_LARGE,
                        format!("media exceeds {MAX_MEDIA_BODY_BYTES} byte limit"),
                    ));
                }
                let declared = parse_part_content_type(hdr_str).unwrap_or_default();
                let resolved_mime = match declared.as_str() {
                    "image/png" | "image/jpeg" | "image/webp" | "image/gif" => {
                        if !matches_image_magic(&declared, content) {
                            return Err((
                                StatusCode::BAD_REQUEST,
                                format!("media bytes do not match declared {declared} header"),
                            ));
                        }
                        declared
                    }
                    "" | "application/octet-stream" => sniff_image_mime(content)
                        .ok_or_else(|| {
                            (
                                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                                "unsupported or unrecognised media image format".to_owned(),
                            )
                        })?
                        .to_owned(),
                    other => {
                        return Err((
                            StatusCode::UNSUPPORTED_MEDIA_TYPE,
                            format!("unsupported media Content-Type {other:?}"),
                        ));
                    }
                };
                media_part = Some((resolved_mime, content.to_vec()));
            }
            "title" | "text" | "url" | "save" | "idempotency_key" => {
                if content.len() > MAX_MULTIPART_FIELD_BYTES {
                    return Err((
                        StatusCode::PAYLOAD_TOO_LARGE,
                        format!(
                            "multipart field {field_name:?} exceeds {MAX_MULTIPART_FIELD_BYTES} bytes"
                        ),
                    ));
                }
                let val = std::str::from_utf8(content).map_err(|_| {
                    (
                        StatusCode::BAD_REQUEST,
                        format!("multipart field {field_name:?} must be valid UTF-8"),
                    )
                })?;
                match field_name.as_str() {
                    "title" => title_field = Some(val.to_owned()),
                    "text" => text_field = Some(val.to_owned()),
                    "url" => url_field = Some(val.to_owned()),
                    "idempotency_key" => idem_field = Some(val.to_owned()),
                    "save" => {
                        let t = val.trim();
                        save_field = t == "1"
                            || t.eq_ignore_ascii_case("true")
                            || t.eq_ignore_ascii_case("yes")
                            || t.eq_ignore_ascii_case("on");
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    let url = clean_optional_url(url_field.or(header_url))?;
    let idem = clean_optional_idempotency(idem_field.or(header_idem))?;
    let save = save_field || header_save;
    let raw_title = title_field.or(header_title);

    if let Some((mime, bytes)) = media_part {
        let fallback_title = if raw_title.as_deref().is_none_or(|t| t.trim().is_empty()) {
            text_field.as_deref().and_then(|t| {
                let first_line: String = t
                    .trim()
                    .lines()
                    .next()
                    .unwrap_or("")
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(MAX_TITLE_CHARS)
                    .collect();
                (!first_line.is_empty()).then_some(first_line)
            })
        } else {
            None
        };
        let title = clean_optional_title(fallback_title.or(raw_title))?;
        let uti = mime_to_uti(&mime).ok_or_else(|| {
            (
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                format!("unsupported image type: {mime}"),
            )
        })?;
        let mut reps = vec![RawRepresentation {
            uti: uti.to_owned(),
            bytes,
        }];
        if let Some(u) = url {
            reps.push(RawRepresentation {
                uti: SOURCE_URL_UTI.to_owned(),
                bytes: u.into_bytes(),
            });
        }
        return Ok(ParsedClip {
            representations: reps,
            title,
            save,
            role: None,
            idempotency_key: idem,
        });
    }

    let title = clean_optional_title(raw_title)?;
    let mut combined = text_field.unwrap_or_default().trim().to_owned();
    if let Some(ref u) = url
        && (combined.is_empty() || !combined.contains(u.as_str()))
    {
        if combined.is_empty() {
            combined = u.clone();
        } else {
            combined.push('\n');
            combined.push_str(u);
        }
    }
    if combined.is_empty()
        && let Some(ref t) = title
    {
        combined = t.clone();
    }
    if combined.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "multipart upload contained neither media nor text/url".to_owned(),
        ));
    }
    let mut reps = vec![RawRepresentation {
        uti: PLAIN_TEXT.to_owned(),
        bytes: combined.into_bytes(),
    }];
    if let Some(u) = url {
        reps.push(RawRepresentation {
            uti: SOURCE_URL_UTI.to_owned(),
            bytes: u.into_bytes(),
        });
    }
    Ok(ParsedClip {
        representations: reps,
        title,
        save,
        role: None,
        idempotency_key: idem,
    })
}

pub(super) fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn matches_image_magic(mime: &str, bytes: &[u8]) -> bool {
    match mime {
        "image/png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "image/jpeg" => bytes.starts_with(b"\xFF\xD8\xFF"),
        "image/webp" => bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP",
        "image/gif" => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
        _ => false,
    }
}

fn clean_optional_title(raw: Option<String>) -> Result<Option<String>, (StatusCode, String)> {
    let Some(s) = raw else {
        return Ok(None);
    };
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > MAX_TITLE_CHARS {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("title must be at most {MAX_TITLE_CHARS} characters"),
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err((
            StatusCode::BAD_REQUEST,
            "title must not contain control characters".to_owned(),
        ));
    }
    Ok(Some(trimmed.to_owned()))
}

fn validate_http_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_URL_BYTES {
        return None;
    }
    let parsed = Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return None;
    }
    Some(parsed.to_string())
}

pub(super) fn validate_base_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_URL_BYTES {
        return None;
    }
    let parsed = Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().is_none()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    Some(parsed.as_str().trim_end_matches('/').to_owned())
}

fn clean_optional_url(raw: Option<String>) -> Result<Option<String>, (StatusCode, String)> {
    let Some(s) = raw else {
        return Ok(None);
    };
    if s.trim().is_empty() {
        return Ok(None);
    }
    validate_http_url(&s).map(Some).ok_or_else(|| {
        (
            StatusCode::BAD_REQUEST,
            "source URL must be a valid http:// or https:// URL".to_owned(),
        )
    })
}

fn clean_optional_idempotency(raw: Option<String>) -> Result<Option<String>, (StatusCode, String)> {
    let Some(s) = raw else {
        return Ok(None);
    };
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.len() > 128 || trimmed.chars().any(char::is_control) {
        return Err((
            StatusCode::BAD_REQUEST,
            "idempotency key must be 1..=128 printable characters".to_owned(),
        ));
    }
    Ok(Some(trimmed.to_owned()))
}

pub(super) fn slugify_device(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut last_dash = false;
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "device".to_owned()
    } else {
        out
    }
}
