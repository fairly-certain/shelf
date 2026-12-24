//! Deterministic, allocation-lean content recognition for clipboard items:
//! files, images (including fast header dimension inspection and SVG), colours (Hex/RGB/HSL/OKLCH),
//! links/URIs, code/structured formats across 16 languages, and plain text + token hints.

use shelf_protocol::{
    CodeLanguage, CodeMeta, ColourMeta, ContentHash, ContentKind, FileEntry, FileMeta, ImageFormat,
    ImageMeta, ItemDetails, LinkMeta, TextMeta, TokenHint,
};

/// Maximum UTF-8 bytes retained directly inside card `preview_text`.
pub const MAX_PREVIEW_BYTES: usize = 1_024;
/// Maximum UTF-8 bytes indexed into `search_text` per item to keep FTS5 lean and fast.
pub const MAX_SEARCH_BYTES: usize = 32_768;

/// Input payload snapshot passed to [`classify`].
#[derive(Debug, Default)]
pub struct ClassificationInput<'a> {
    /// Plain UTF-8 text representation if available.
    pub plain_text: Option<&'a str>,
    /// The URL that was itself copied (`public.url`). Never the page a clip was copied from.
    pub explicit_url: Option<&'a str>,
    /// Optional URL page title.
    pub url_title: Option<&'a str>,
    /// File paths extracted from `public.file-url` representations.
    pub file_paths: &'a [String],
    /// Raw image bytes if an image representation is present (and no text/file overrides).
    pub image_bytes: Option<&'a [u8]>,
    /// Hint UTI/MIME for the raw image representation.
    pub image_hint: Option<&'a str>,
}

/// Output of [`classify`]: structured details, bounded card preview, and normalised search body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassificationResult {
    pub kind: ContentKind,
    pub details: ItemDetails,
    pub title: Option<String>,
    pub preview_text: String,
    pub search_text: String,
}

/// Computes the canonical BLAKE3 [`ContentHash`] of raw bytes.
#[must_use]
pub fn hash_bytes(bytes: &[u8]) -> ContentHash {
    ContentHash(*blake3::hash(bytes).as_bytes())
}

/// Classifies a clipboard payload deterministically in priority order:
/// 1. Files (`public.file-url`)
/// 2. Raster images (when primary payload is image without file list)
/// 3. Inline SVG markup
/// 4. Colour literals (`#hex`, `rgb()`, `hsl()`, `oklch()`)
/// 5. Links / URIs
/// 6. Code / structured formats (JSON, SQL, Diff, Shell, Rust, TS/JS, Python, Swift, Go, etc.)
/// 7. Plain / rich text with structured token hints
#[must_use]
pub fn classify(input: &ClassificationInput<'_>) -> ClassificationResult {
    if !input.file_paths.is_empty() {
        return classify_files(input.file_paths);
    }

    if let Some(bytes) = input.image_bytes
        && input.plain_text.is_none_or(|t| t.trim().is_empty())
    {
        return classify_image(bytes, input.image_hint);
    }

    if let Some(raw_text) = input.plain_text {
        let trimmed = raw_text.trim();
        if !trimmed.is_empty() {
            if is_svg_markup(trimmed) {
                return classify_svg(trimmed);
            }
            if let Some(colour) = parse_colour(trimmed) {
                let hex = colour.to_hex();
                let search = format!(
                    "{} {} {} {}",
                    colour.original,
                    hex,
                    colour.to_rgb_css(),
                    colour.to_oklch_css()
                );
                return ClassificationResult {
                    kind: ContentKind::Colour,
                    details: ItemDetails::Colour(colour),
                    title: Some(hex.clone()),
                    preview_text: hex,
                    search_text: search,
                };
            }
            if let Some(link) = parse_link(trimmed, input.url_title) {
                let title = link.title.clone().or_else(|| Some(link.host.clone()));
                let preview = truncate_utf8(&link.url, MAX_PREVIEW_BYTES);
                let search = match &link.title {
                    Some(t) => format!("{t} {} {}", link.host, link.url),
                    None => format!("{} {}", link.host, link.url),
                };
                return ClassificationResult {
                    kind: ContentKind::Link,
                    details: ItemDetails::Link(link),
                    title,
                    preview_text: preview,
                    search_text: truncate_utf8(&search, MAX_SEARCH_BYTES),
                };
            }
            if let Some(lang) = detect_code_language(trimmed) {
                let meta = CodeMeta {
                    language: lang,
                    line_count: count_lines(trimmed),
                    char_count: u32::try_from(trimmed.chars().count()).unwrap_or(u32::MAX),
                };
                return ClassificationResult {
                    kind: ContentKind::Code,
                    details: ItemDetails::Code(meta),
                    title: Some(lang.label().to_owned()),
                    preview_text: truncate_utf8(trimmed, MAX_PREVIEW_BYTES),
                    search_text: truncate_utf8(trimmed, MAX_SEARCH_BYTES),
                };
            }
            let meta = TextMeta {
                char_count: u32::try_from(trimmed.chars().count()).unwrap_or(u32::MAX),
                word_count: u32::try_from(trimmed.split_whitespace().count()).unwrap_or(u32::MAX),
                line_count: count_lines(trimmed),
                token_hint: detect_token_hint(trimmed),
            };
            return ClassificationResult {
                kind: ContentKind::Text,
                details: ItemDetails::Text(meta),
                title: None,
                preview_text: truncate_utf8(trimmed, MAX_PREVIEW_BYTES),
                search_text: truncate_utf8(trimmed, MAX_SEARCH_BYTES),
            };
        }
    }

    if let Some(url) = input.explicit_url
        && let Some(link) = parse_link(url.trim(), input.url_title)
    {
        let title = link.title.clone().or_else(|| Some(link.host.clone()));
        let preview = truncate_utf8(&link.url, MAX_PREVIEW_BYTES);
        let search = format!("{} {}", link.host, link.url);
        return ClassificationResult {
            kind: ContentKind::Link,
            details: ItemDetails::Link(link),
            title,
            preview_text: preview,
            search_text: truncate_utf8(&search, MAX_SEARCH_BYTES),
        };
    }

    if let Some(bytes) = input.image_bytes {
        return classify_image(bytes, input.image_hint);
    }

    ClassificationResult {
        kind: ContentKind::Text,
        details: ItemDetails::Text(TextMeta {
            char_count: 0,
            word_count: 0,
            line_count: 0,
            token_hint: None,
        }),
        title: None,
        preview_text: String::new(),
        search_text: String::new(),
    }
}

fn classify_files(paths: &[String]) -> ClassificationResult {
    let entries: Vec<FileEntry> = paths
        .iter()
        .map(|raw| {
            let clean = raw.strip_prefix("file://").unwrap_or(raw);
            let trimmed = clean.trim_end_matches('/');
            let file_name = trimmed
                .rsplit('/')
                .next()
                .filter(|s| !s.is_empty())
                .unwrap_or(trimmed)
                .to_owned();
            let extension = file_name
                .rsplit_once('.')
                .filter(|(stem, ext)| !stem.is_empty() && !ext.is_empty() && ext.len() <= 12)
                .map(|(_, ext)| ext.to_ascii_lowercase());
            FileEntry {
                path: clean.to_owned(),
                file_name,
                extension,
                is_dir: raw.ends_with('/'),
                byte_size: None,
                modified_at_ms: None,
            }
        })
        .collect();

    let title = if entries.len() == 1 {
        Some(entries[0].file_name.clone())
    } else {
        Some(format!("{} files", entries.len()))
    };
    let preview = entries
        .iter()
        .take(5)
        .map(|e| e.file_name.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let search = entries
        .iter()
        .map(|e| format!("{} {}", e.file_name, e.path))
        .collect::<Vec<_>>()
        .join(" ");

    ClassificationResult {
        kind: ContentKind::File,
        details: ItemDetails::File(FileMeta {
            entries,
            thumb_hash: None,
        }),
        title,
        preview_text: truncate_utf8(&preview, MAX_PREVIEW_BYTES),
        search_text: truncate_utf8(&search, MAX_SEARCH_BYTES),
    }
}

fn classify_image(bytes: &[u8], hint: Option<&str>) -> ClassificationResult {
    let (format, width, height) = sniff_image_header(bytes, hint);
    let dims = if width > 0 && height > 0 {
        format!("{} · {width}×{height}", format.label())
    } else {
        format.label().to_owned()
    };
    ClassificationResult {
        kind: ContentKind::Image,
        details: ItemDetails::Image(ImageMeta {
            width,
            height,
            format,
            byte_size: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
            thumb_hash: None,
        }),
        title: Some(dims.clone()),
        preview_text: dims.clone(),
        search_text: format!("image {} {dims}", format.label()),
    }
}

fn classify_svg(svg: &str) -> ClassificationResult {
    ClassificationResult {
        kind: ContentKind::Image,
        details: ItemDetails::Image(ImageMeta {
            width: 0,
            height: 0,
            format: ImageFormat::Svg,
            byte_size: u64::try_from(svg.len()).unwrap_or(u64::MAX),
            thumb_hash: None,
        }),
        title: Some("SVG".to_owned()),
        preview_text: truncate_utf8(svg, MAX_PREVIEW_BYTES),
        search_text: format!("svg image {}", truncate_utf8(svg, 4_096)),
    }
}

fn is_svg_markup(s: &str) -> bool {
    let head = s.trim_start_matches('\u{feff}').trim_start();
    let lower_start = head
        .get(..head.len().min(64))
        .unwrap_or(head)
        .to_ascii_lowercase();
    (lower_start.starts_with("<svg") || (lower_start.starts_with("<?xml") && s.contains("<svg")))
        && s.contains("</svg>")
}

/// Inspects image format and dimensions from header bytes without full image decoding.
#[must_use]
pub fn sniff_image_header(bytes: &[u8], hint: Option<&str>) -> (ImageFormat, u32, u32) {
    // PNG: 8-byte signature + IHDR chunk (width at 16..20, height at 20..24)
    if bytes.len() >= 24 && bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        return (ImageFormat::Png, w, h);
    }
    // GIF: GIF87a / GIF89a (width u16 LE at 6..8, height u16 LE at 8..10)
    if bytes.len() >= 10 && (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        let w = u32::from(u16::from_le_bytes([bytes[6], bytes[7]]));
        let h = u32::from(u16::from_le_bytes([bytes[8], bytes[9]]));
        return (ImageFormat::Gif, w, h);
    }
    // BMP
    if bytes.len() >= 26 && bytes.starts_with(b"BM") {
        let w = i32::from_le_bytes([bytes[18], bytes[19], bytes[20], bytes[21]]).unsigned_abs();
        let h = i32::from_le_bytes([bytes[22], bytes[23], bytes[24], bytes[25]]).unsigned_abs();
        return (ImageFormat::Bmp, w, h);
    }
    // WebP (RIFF....WEBP)
    if bytes.len() >= 30 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        if &bytes[12..16] == b"VP8X" {
            let w = 1 + u32::from_le_bytes([bytes[24], bytes[25], bytes[26], 0]);
            let h = 1 + u32::from_le_bytes([bytes[27], bytes[28], bytes[29], 0]);
            return (ImageFormat::Webp, w, h);
        }
        if &bytes[12..16] == b"VP8L" && bytes.len() >= 25 {
            let bits = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
            let w = (bits & 0x3fff) + 1;
            let h = ((bits >> 14) & 0x3fff) + 1;
            return (ImageFormat::Webp, w, h);
        }
        if &bytes[12..16] == b"VP8 " && bytes.len() >= 30 {
            let w = u32::from(u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3fff);
            let h = u32::from(u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3fff);
            return (ImageFormat::Webp, w, h);
        }
        return (ImageFormat::Webp, 0, 0);
    }
    // JPEG SOF marker scan
    if bytes.len() >= 4 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
        let (w, h) = parse_jpeg_dimensions(bytes);
        return (ImageFormat::Jpeg, w, h);
    }
    // TIFF (II*\0 or MM\0*)
    if bytes.len() >= 4 && (bytes.starts_with(b"II\x2a\x00") || bytes.starts_with(b"MM\x00\x2a")) {
        return (ImageFormat::Tiff, 0, 0);
    }
    // HEIC/HEIF ISO BMFF ftyp box
    if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        let brand = &bytes[8..12];
        if matches!(brand, b"heic" | b"heix" | b"hevc" | b"mif1" | b"msf1") {
            return (ImageFormat::Heic, 0, 0);
        }
    }
    let fmt = match hint.unwrap_or("").to_ascii_lowercase().as_str() {
        s if s.contains("png") => ImageFormat::Png,
        s if s.contains("jpeg") || s.contains("jpg") => ImageFormat::Jpeg,
        s if s.contains("webp") => ImageFormat::Webp,
        s if s.contains("tiff") => ImageFormat::Tiff,
        s if s.contains("heic") || s.contains("heif") => ImageFormat::Heic,
        s if s.contains("gif") => ImageFormat::Gif,
        s if s.contains("svg") => ImageFormat::Svg,
        _ => ImageFormat::Unknown,
    };
    (fmt, 0, 0)
}

fn parse_jpeg_dimensions(bytes: &[u8]) -> (u32, u32) {
    let mut i = 2usize;
    while i + 4 < bytes.len() {
        if bytes[i] != 0xFF {
            i += 1;
            continue;
        }
        while i < bytes.len() && bytes[i] == 0xFF {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let marker = bytes[i];
        i += 1;
        if marker == 0xD9 || marker == 0xDA {
            break;
        }
        if i + 2 > bytes.len() {
            break;
        }
        let seg_len = usize::from(u16::from_be_bytes([bytes[i], bytes[i + 1]]));
        if seg_len < 2 || i + seg_len > bytes.len() {
            break;
        }
        let is_sof = matches!(
            marker,
            0xC0 | 0xC1
                | 0xC2
                | 0xC3
                | 0xC5
                | 0xC6
                | 0xC7
                | 0xC9
                | 0xCA
                | 0xCB
                | 0xCD
                | 0xCE
                | 0xCF
        );
        if is_sof && i + 7 <= bytes.len() {
            let h = u32::from(u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]));
            let w = u32::from(u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]));
            return (w, h);
        }
        i += seg_len;
    }
    (0, 0)
}

/// Parses CSS and hex colour literals (`#RGB`, `#RGBA`, `#RRGGBB`, `#RRGGBBAA`, `rgb()`, `rgba()`,
/// `hsl()`, `hsla()`, `oklch()`).
#[must_use]
pub fn parse_colour(input: &str) -> Option<ColourMeta> {
    let s = input.trim().trim_end_matches(';').trim();
    if s.len() > 64 || s.contains('\n') {
        return None;
    }
    if let Some(hex) = s
        .strip_prefix('#')
        .or_else(|| s.strip_prefix("0x"))
        .or_else(|| s.strip_prefix("0X"))
    {
        let bytes = hex.as_bytes();
        let (r, g, b, a) = match bytes.len() {
            3 => (
                dup_hex(bytes[0])?,
                dup_hex(bytes[1])?,
                dup_hex(bytes[2])?,
                255,
            ),
            4 => (
                dup_hex(bytes[0])?,
                dup_hex(bytes[1])?,
                dup_hex(bytes[2])?,
                dup_hex(bytes[3])?,
            ),
            6 => (
                pair_hex(bytes[0], bytes[1])?,
                pair_hex(bytes[2], bytes[3])?,
                pair_hex(bytes[4], bytes[5])?,
                255,
            ),
            8 => (
                pair_hex(bytes[0], bytes[1])?,
                pair_hex(bytes[2], bytes[3])?,
                pair_hex(bytes[4], bytes[5])?,
                pair_hex(bytes[6], bytes[7])?,
            ),
            _ => return None,
        };
        return Some(ColourMeta {
            r,
            g,
            b,
            a,
            original: s.to_owned(),
        });
    }

    let lower = s.to_ascii_lowercase();
    if let Some(inner) = lower
        .strip_prefix("rgba(")
        .or_else(|| lower.strip_prefix("rgb("))
        .and_then(|v| v.strip_suffix(')'))
    {
        return parse_rgb_fn(inner, s);
    }
    if let Some(inner) = lower
        .strip_prefix("hsla(")
        .or_else(|| lower.strip_prefix("hsl("))
        .and_then(|v| v.strip_suffix(')'))
    {
        return parse_hsl_fn(inner, s);
    }
    if let Some(inner) = lower
        .strip_prefix("oklch(")
        .and_then(|v| v.strip_suffix(')'))
    {
        return parse_oklch_fn(inner, s);
    }
    None
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn dup_hex(b: u8) -> Option<u8> {
    let v = hex_val(b)?;
    Some((v << 4) | v)
}

fn pair_hex(hi: u8, lo: u8) -> Option<u8> {
    Some((hex_val(hi)? << 4) | hex_val(lo)?)
}

fn split_css_args(inner: &str) -> Vec<&str> {
    inner
        .split(|c: char| c == ',' || c == '/' || c.is_whitespace())
        .filter(|part| !part.is_empty())
        .collect()
}

fn parse_alpha(tok: &str) -> Option<u8> {
    if let Some(pct) = tok.strip_suffix('%') {
        let v: f64 = pct.parse().ok()?;
        if !(0.0..=100.0).contains(&v) {
            return None;
        }
        return Some(float_to_u8(v / 100.0 * 255.0));
    }
    let v: f64 = tok.parse().ok()?;
    if !(0.0..=1.0).contains(&v) {
        return None;
    }
    Some(float_to_u8(v * 255.0))
}

fn parse_rgb_channel(tok: &str) -> Option<u8> {
    if let Some(pct) = tok.strip_suffix('%') {
        let v: f64 = pct.parse().ok()?;
        if !(0.0..=100.0).contains(&v) {
            return None;
        }
        return Some(float_to_u8(v / 100.0 * 255.0));
    }
    let v: f64 = tok.parse().ok()?;
    if !(0.0..=255.0).contains(&v) {
        return None;
    }
    Some(float_to_u8(v))
}

fn parse_rgb_fn(inner: &str, original: &str) -> Option<ColourMeta> {
    let parts = split_css_args(inner);
    if parts.len() != 3 && parts.len() != 4 {
        return None;
    }
    let r = parse_rgb_channel(parts[0])?;
    let g = parse_rgb_channel(parts[1])?;
    let b = parse_rgb_channel(parts[2])?;
    let a = if parts.len() == 4 {
        parse_alpha(parts[3])?
    } else {
        255
    };
    Some(ColourMeta {
        r,
        g,
        b,
        a,
        original: original.to_owned(),
    })
}

fn parse_hsl_fn(inner: &str, original: &str) -> Option<ColourMeta> {
    let parts = split_css_args(inner);
    if parts.len() != 3 && parts.len() != 4 {
        return None;
    }
    let h_str = parts[0].strip_suffix("deg").unwrap_or(parts[0]);
    let h: f64 = h_str.parse().ok()?;
    let s: f64 = parts[1].strip_suffix('%')?.parse().ok()?;
    let l: f64 = parts[2].strip_suffix('%')?.parse().ok()?;
    if !(0.0..=100.0).contains(&s) || !(0.0..=100.0).contains(&l) {
        return None;
    }
    let a = if parts.len() == 4 {
        parse_alpha(parts[3])?
    } else {
        255
    };
    let h_norm = ((h % 360.0) + 360.0) % 360.0;
    let s_norm = s / 100.0;
    let l_norm = l / 100.0;
    let c = (1.0 - (2.0 * l_norm - 1.0).abs()) * s_norm;
    let x = c * (1.0 - ((h_norm / 60.0) % 2.0 - 1.0).abs());
    let m = l_norm - c / 2.0;
    let (rf, gf, bf) = match h_norm as u32 {
        0..60 => (c, x, 0.0),
        60..120 => (x, c, 0.0),
        120..180 => (0.0, c, x),
        180..240 => (0.0, x, c),
        240..300 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    Some(ColourMeta {
        r: float_to_u8((rf + m) * 255.0),
        g: float_to_u8((gf + m) * 255.0),
        b: float_to_u8((bf + m) * 255.0),
        a,
        original: original.to_owned(),
    })
}

fn parse_oklch_fn(inner: &str, original: &str) -> Option<ColourMeta> {
    let parts = split_css_args(inner);
    if parts.len() != 3 && parts.len() != 4 {
        return None;
    }
    let ok_l = if let Some(pct) = parts[0].strip_suffix('%') {
        pct.parse::<f64>().ok()? / 100.0
    } else {
        parts[0].parse::<f64>().ok()?
    };
    let ok_c: f64 = parts[1].parse().ok()?;
    let h_deg: f64 = parts[2]
        .strip_suffix("deg")
        .unwrap_or(parts[2])
        .parse()
        .ok()?;
    if !(0.0..=1.0).contains(&ok_l) || !(0.0..=0.5).contains(&ok_c) {
        return None;
    }
    let a = if parts.len() == 4 {
        parse_alpha(parts[3])?
    } else {
        255
    };
    let h_rad = h_deg.to_radians();
    let ok_a = ok_c * h_rad.cos();
    let ok_b = ok_c * h_rad.sin();

    let l_ = ok_l + 0.396_337_777_4 * ok_a + 0.215_803_757_3 * ok_b;
    let m_ = ok_l - 0.105_561_345_8 * ok_a - 0.063_854_172_8 * ok_b;
    let s_ = ok_l - 0.089_484_177_5 * ok_a - 1.291_485_548_0 * ok_b;

    let l = l_ * l_ * l_;
    let m = m_ * m_ * m_;
    let s = s_ * s_ * s_;

    let lr = 4.076_741_662_1 * l - 3.307_711_591_3 * m + 0.230_969_929_2 * s;
    let lg = -1.268_438_004_6 * l + 2.609_757_401_1 * m - 0.341_319_396_5 * s;
    let lb = -0.004_196_086_3 * l - 0.703_418_614_7 * m + 1.707_614_701_0 * s;

    Some(ColourMeta {
        r: float_to_u8(linear_to_srgb(lr) * 255.0),
        g: float_to_u8(linear_to_srgb(lg) * 255.0),
        b: float_to_u8(linear_to_srgb(lb) * 255.0),
        a,
        original: original.to_owned(),
    })
}

fn linear_to_srgb(x: f64) -> f64 {
    let c = x.clamp(0.0, 1.0);
    if c <= 0.003_130_8 {
        12.92 * c
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    }
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn float_to_u8(v: f64) -> u8 {
    v.clamp(0.0, 255.0).round() as u8
}

/// Parses single-line URLs and common deep links (`https://`, `http://`, `ssh://`, `sw://`, etc.).
#[must_use]
pub fn parse_link(input: &str, title: Option<&str>) -> Option<LinkMeta> {
    let s = input.trim();
    if s.is_empty() || s.len() > 4_096 || s.chars().any(char::is_whitespace) {
        return None;
    }
    let (scheme_raw, rest) = s.split_once("://")?;
    let scheme = scheme_raw.to_ascii_lowercase();
    let allowed = matches!(
        scheme.as_str(),
        "http" | "https" | "ssh" | "ftp" | "sw" | "figma" | "slack" | "obsidian" | "linear"
    );
    if !allowed || rest.is_empty() {
        return None;
    }
    let (authority, path) = match rest.find(['/', '?', '#']) {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = if host_port.starts_with('[') {
        host_port
    } else {
        host_port.split(':').next().unwrap_or(host_port)
    };
    if host.is_empty()
        || (!host.contains('.')
            && !host.eq_ignore_ascii_case("localhost")
            && !matches!(scheme.as_str(), "sw" | "obsidian" | "slack" | "linear"))
    {
        return None;
    }
    let path_preview = truncate_utf8(path, 160);
    Some(LinkMeta {
        url: s.to_owned(),
        scheme,
        host: host.to_ascii_lowercase(),
        path_preview,
        title: title
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(ToOwned::to_owned),
    })
}

/// Deterministic fast language classifier for code, config, queries, diffs, and stack traces.
#[must_use]
pub fn detect_code_language(input: &str) -> Option<CodeLanguage> {
    let s = input.trim();
    if s.len() < 4 {
        return None;
    }

    // 1. Diff / patch
    if s.starts_with("diff --git ")
        || (s.contains("\n@@ -") && (s.contains("\n+++ ") || s.contains("\n--- ")))
    {
        return Some(CodeLanguage::Diff);
    }

    // 2. JSON object or array
    if ((s.starts_with('{') && s.ends_with('}')) || (s.starts_with('[') && s.ends_with(']')))
        && (s.contains("\":") || s.contains("\": "))
    {
        return Some(CodeLanguage::Json);
    }

    // 3. HTML / XML markup
    let head_lower = s.get(..s.len().min(64)).unwrap_or(s).to_ascii_lowercase();
    if head_lower.starts_with("<!doctype html")
        || head_lower.starts_with("<html")
        || ((s.starts_with('<') && s.ends_with('>'))
            && (s.contains("</div")
                || s.contains("</span")
                || s.contains("</p>")
                || s.contains("</section")
                || s.contains("</script")))
    {
        return Some(CodeLanguage::Html);
    }

    // 4. Stack traces
    if s.contains("Traceback (most recent call last):")
        || s.contains("thread '") && s.contains("panicked at")
        || (s.contains("Error:") && s.contains("\n    at "))
    {
        return Some(CodeLanguage::StackTrace);
    }

    // 5. Shell scripts & common CLI commands
    if s.starts_with("#!/") || looks_like_shell_command(s) {
        return Some(CodeLanguage::Shell);
    }

    // 6. SQL (handles both single-line and multiline queries)
    let upper_head: String = s.chars().take(256).flat_map(char::to_uppercase).collect();
    let has_word = |kw: &str| upper_head.split_whitespace().any(|w| w == kw);
    if ((upper_head.starts_with("SELECT ") || upper_head.starts_with("SELECT\n"))
        && has_word("FROM"))
        || upper_head.starts_with("CREATE TABLE ")
        || upper_head.starts_with("INSERT INTO ")
        || upper_head.starts_with("ALTER TABLE ")
        || ((upper_head.starts_with("UPDATE ") || upper_head.starts_with("UPDATE\n"))
            && has_word("SET"))
        || upper_head.starts_with("DELETE FROM ")
        || ((upper_head.starts_with("WITH ") || upper_head.starts_with("WITH\n"))
            && (upper_head.contains(" AS (") || upper_head.contains(" AS(")))
    {
        return Some(CodeLanguage::Sql);
    }

    // 7. TOML (e.g. Cargo.toml)
    if s.contains('\n')
        && s.lines().any(|l| {
            let t = l.trim();
            t.starts_with('[') && t.ends_with(']') && !t.contains(' ')
        })
        && s.lines().filter(|l| l.contains(" = ")).count() >= 2
    {
        return Some(CodeLanguage::Toml);
    }

    // 8. Programming language weighted scoring
    let mut scores = [
        (CodeLanguage::Rust, score_rust(s)),
        (CodeLanguage::TypeScript, score_typescript(s)),
        (CodeLanguage::JavaScript, score_javascript(s)),
        (CodeLanguage::Python, score_python(s)),
        (CodeLanguage::Swift, score_swift(s)),
        (CodeLanguage::Go, score_go(s)),
        (CodeLanguage::Css, score_css(s)),
        (CodeLanguage::Yaml, score_yaml(s)),
        (CodeLanguage::Markdown, score_markdown(s)),
    ];
    scores.sort_by_key(|a| std::cmp::Reverse(a.1));
    if scores[0].1 >= 3 {
        return Some(scores[0].0);
    }

    None
}

fn looks_like_shell_command(s: &str) -> bool {
    let first = s.lines().next().unwrap_or("").trim();
    let cmd = first.strip_prefix("$ ").unwrap_or(first);
    let mut words = cmd.split_whitespace();
    let first_word = words.next().unwrap_or("");
    let second_word = words.next().unwrap_or("");
    if first_word == "export" {
        return second_word.contains('=');
    }
    let known_cli = matches!(
        first_word,
        "git"
            | "cargo"
            | "rustup"
            | "ssh"
            | "scp"
            | "rsync"
            | "curl"
            | "wget"
            | "docker"
            | "kubectl"
            | "brew"
            | "npm"
            | "pnpm"
            | "bun"
            | "uv"
            | "pytest"
            | "python3"
            | "make"
            | "rg"
            | "fd"
            | "sqlite3"
            | "sw"
            | "chmod"
            | "chown"
            | "sudo"
            | "systemctl"
            | "launchctl"
    );
    if !known_cli {
        return false;
    }
    // Single-word nouns like "git" or "make" alone are plain text; commands have flags/args/pipes.
    cmd.contains(' ')
        && (cmd.contains(" -")
            || cmd.contains(" | ")
            || cmd.contains(" && ")
            || cmd.contains('/')
            || cmd.contains('=')
            || cmd.split_whitespace().count() >= 2)
}

fn score_rust(s: &str) -> u32 {
    let mut score = 0;
    for (pat, weight) in [
        ("fn ", 2),
        ("pub fn ", 3),
        ("pub struct ", 3),
        ("pub enum ", 3),
        ("impl ", 2),
        ("let mut ", 2),
        ("#[derive(", 3),
        ("use ", 1),
        ("::", 1),
        (" -> ", 2),
        ("Result<", 2),
        ("Option<", 2),
        ("match ", 1),
    ] {
        if s.contains(pat) {
            score += weight;
        }
    }
    score
}

fn score_typescript(s: &str) -> u32 {
    let mut score = 0;
    for (pat, weight) in [
        ("interface ", 3),
        ("type ", 1),
        (": string", 2),
        (": number", 2),
        (": boolean", 2),
        ("export const ", 3),
        ("export function ", 3),
        ("export async ", 3),
        ("import ", 1),
        (" from ", 1),
        (" => ", 1),
    ] {
        if s.contains(pat) {
            score += weight;
        }
    }
    score
}

fn score_javascript(s: &str) -> u32 {
    let mut score = 0;
    for (pat, weight) in [
        ("const ", 1),
        ("function ", 2),
        ("async function ", 3),
        ("console.log(", 3),
        ("document.querySelector", 3),
        ("module.exports", 3),
        (" => {", 2),
        ("import ", 1),
        (" from '", 2),
        (" from \"", 2),
    ] {
        if s.contains(pat) {
            score += weight;
        }
    }
    score
}

fn score_python(s: &str) -> u32 {
    let mut score = 0;
    for (pat, weight) in [
        ("def ", 2),
        ("async def ", 3),
        ("class ", 1),
        ("import ", 1),
        ("from ", 1),
        ("if __name__ == ", 3),
        ("self.", 2),
        ("elif ", 2),
        ("print(", 2),
        ("-> ", 1),
    ] {
        if s.contains(pat) {
            score += weight;
        }
    }
    score
}

fn score_swift(s: &str) -> u32 {
    let mut score = 0;
    for (pat, weight) in [
        ("import SwiftUI", 4),
        ("import Foundation", 4),
        ("@State ", 3),
        ("@Published ", 3),
        ("guard let ", 3),
        ("func ", 2),
        ("var body: some View", 4),
        ("struct ", 1),
    ] {
        if s.contains(pat) {
            score += weight;
        }
    }
    score
}

fn score_go(s: &str) -> u32 {
    let mut score = 0;
    for (pat, weight) in [
        ("package ", 2),
        ("func (", 3),
        ("if err != nil", 4),
        ("fmt.Print", 3),
        (" := ", 2),
        ("go func(", 3),
    ] {
        if s.contains(pat) {
            score += weight;
        }
    }
    score
}

fn score_css(s: &str) -> u32 {
    if !s.contains('{') || !s.contains('}') {
        return 0;
    }
    let mut score = 0;
    for (pat, weight) in [
        ("display:", 2),
        ("flex-direction:", 2),
        ("background-color:", 2),
        ("border-radius:", 2),
        ("padding:", 1),
        ("margin:", 1),
        ("@media ", 3),
        ("var(--", 2),
    ] {
        if s.contains(pat) {
            score += weight;
        }
    }
    score
}

fn score_yaml(s: &str) -> u32 {
    let lines: Vec<&str> = s.lines().collect();
    if lines.len() < 3 {
        return 0;
    }
    let kv_lines = lines
        .iter()
        .filter(|l| {
            let t = l.trim();
            if t.is_empty() || t.starts_with('#') || t.starts_with('-') {
                return false;
            }
            if let Some((k, _)) = t.split_once(':') {
                !k.is_empty()
                    && !k.contains(' ')
                    && k.chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            } else {
                false
            }
        })
        .count();
    let has_indent = lines.iter().any(|l| l.starts_with("  "));
    if kv_lines >= 3 && has_indent { 3 } else { 0 }
}

fn score_markdown(s: &str) -> u32 {
    if !s.contains('\n') {
        return 0;
    }
    let mut score = 0;
    if s.lines()
        .any(|l| l.starts_with("# ") || l.starts_with("## "))
    {
        score += 2;
    }
    if s.contains("```") {
        score += 2;
    }
    if s.contains("](") {
        score += 1;
    }
    score
}

/// Detects structured single-value tokens on plain-text items for subtle badge pills.
#[must_use]
pub fn detect_token_hint(s: &str) -> Option<TokenHint> {
    if s.contains('\n') || s.len() > 2_048 {
        return None;
    }
    if is_uuid(s) {
        return Some(TokenHint::Uuid);
    }
    if is_jwt(s) {
        return Some(TokenHint::Jwt);
    }
    if is_email(s) {
        return Some(TokenHint::Email);
    }
    if s.parse::<std::net::IpAddr>().is_ok() {
        return Some(TokenHint::IpAddress);
    }
    if s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Some(TokenHint::GitSha);
    }
    if (s.len() == 10 || s.len() == 13)
        && s.bytes().all(|b| b.is_ascii_digit())
        && (s.starts_with('1') || s.starts_with('2'))
    {
        return Some(TokenHint::UnixTimestamp);
    }
    if (s.starts_with('/') || s.starts_with("~/")) && !s.contains(' ') && s.len() > 2 {
        return Some(TokenHint::FilePath);
    }
    None
}

fn is_uuid(s: &str) -> bool {
    if s.len() != 36 {
        return false;
    }
    for (i, b) in s.bytes().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if b != b'-' {
                return false;
            }
        } else if !b.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

fn is_jwt(s: &str) -> bool {
    if !s.starts_with("eyJ") {
        return false;
    }
    let parts: Vec<&str> = s.split('.').collect();
    parts.len() == 3
        && parts.iter().all(|p| {
            !p.is_empty()
                && p.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
}

fn is_email(s: &str) -> bool {
    if s.len() > 254 || s.chars().any(char::is_whitespace) {
        return false;
    }
    let Some((local, domain)) = s.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && !domain.is_empty()
        && !domain.contains('@')
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
}

fn count_lines(s: &str) -> u32 {
    if s.is_empty() {
        0
    } else {
        u32::try_from(s.lines().count()).unwrap_or(u32::MAX)
    }
}

/// Truncates a string to at most `max_bytes` on a clean UTF-8 character boundary.
#[must_use]
pub fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_hex_rgb_hsl_and_oklch_colours() {
        let hex = classify(&ClassificationInput {
            plain_text: Some("#364962"),
            ..Default::default()
        });
        assert_eq!(hex.kind, ContentKind::Colour);
        assert_eq!(hex.preview_text, "#364962");

        let rgb = parse_colour("rgba(54, 73, 98, 0.5)").unwrap();
        assert_eq!((rgb.r, rgb.g, rgb.b, rgb.a), (54, 73, 98, 128));

        let hsl = parse_colour("hsl(120, 100%, 50%)").unwrap();
        assert_eq!((hsl.r, hsl.g, hsl.b), (0, 255, 0));

        let oklch = parse_colour("oklch(0.65 0.15 240)").unwrap();
        assert_eq!(oklch.a, 255);
        assert!(oklch.b > oklch.r);
    }

    #[test]
    fn recognises_links_and_extracts_host() {
        let res = classify(&ClassificationInput {
            plain_text: Some("https://fairlycertain.dev/shelf/plan?v=1"),
            ..Default::default()
        });
        assert_eq!(res.kind, ContentKind::Link);
        let ItemDetails::Link(link) = res.details else {
            panic!("expected link");
        };
        assert_eq!(link.host, "fairlycertain.dev");
        assert_eq!(link.path_preview, "/shelf/plan?v=1");
    }

    #[test]
    fn recognises_code_languages() {
        let cases = [
            (
                "pub fn main() -> Result<(), String> { let mut x = 1; Ok(()) }",
                CodeLanguage::Rust,
            ),
            (
                r#"{"name": "shelf", "version": "0.1.0"}"#,
                CodeLanguage::Json,
            ),
            (
                "SELECT id, title FROM items WHERE is_saved = 1;",
                CodeLanguage::Sql,
            ),
            (
                "SELECT kind, count(*) AS total\nFROM items\nWHERE deleted_at_ms IS NULL\nGROUP BY kind;",
                CodeLanguage::Sql,
            ),
            (
                "git status -sb && cargo test --workspace",
                CodeLanguage::Shell,
            ),
            (
                "diff --git a/src/lib.rs b/src/lib.rs\n@@ -1,2 +1,2 @@\n-old\n+new",
                CodeLanguage::Diff,
            ),
            (
                "export interface ClipCard { id: string; pinned: boolean; }",
                CodeLanguage::TypeScript,
            ),
        ];
        for (snippet, expected) in cases {
            let res = classify(&ClassificationInput {
                plain_text: Some(snippet),
                ..Default::default()
            });
            assert_eq!(res.kind, ContentKind::Code, "failed for: {snippet}");
            let ItemDetails::Code(meta) = res.details else {
                panic!("expected code meta");
            };
            assert_eq!(meta.language, expected, "wrong lang for: {snippet}");
        }
    }

    #[test]
    fn recognises_png_header_dimensions_and_files() {
        let mut png = vec![0u8; 24];
        png[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        png[16..20].copy_from_slice(&2880u32.to_be_bytes());
        png[20..24].copy_from_slice(&1800u32.to_be_bytes());
        let img = classify(&ClassificationInput {
            image_bytes: Some(&png),
            image_hint: Some("public.png"),
            ..Default::default()
        });
        assert_eq!(img.kind, ContentKind::Image);
        let ItemDetails::Image(meta) = img.details else {
            panic!("expected image");
        };
        assert_eq!(
            (meta.format, meta.width, meta.height),
            (ImageFormat::Png, 2880, 1800)
        );

        let files = vec!["file:///Users/micheal/Desktop/diagram.png".to_owned()];
        let file_res = classify(&ClassificationInput {
            file_paths: &files,
            ..Default::default()
        });
        assert_eq!(file_res.kind, ContentKind::File);
        assert_eq!(file_res.title.as_deref(), Some("diagram.png"));
    }

    #[test]
    fn recognises_plain_text_token_hints() {
        assert_eq!(
            detect_token_hint("550e8400-e29b-41d4-a716-446655440000"),
            Some(TokenHint::Uuid)
        );
        assert_eq!(
            detect_token_hint("micheal@fairlycertain.dev"),
            Some(TokenHint::Email)
        );
        assert_eq!(
            detect_token_hint("eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.abc_123"),
            Some(TokenHint::Jwt)
        );
        assert_eq!(
            detect_token_hint("74553320438908d3983694841e008238b77042cc"),
            Some(TokenHint::GitSha)
        );
    }
}
