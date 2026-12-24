//! Apple UTI to MIME mapping and ephemeral/internal UTI filtering.

/// Ephemeral or app-internal UTIs from Paste/Raycast/Chromium that carry no paste fidelity and
/// only bloat storage.
const IGNORED_UTIS: &[&str] = &[
    "com.wiheads.paste",
    "com.raycast.RestoredType",
    "org.chromium.internal.source-rfh-token",
    "org.chromium.web-custom-data",
    "org.nspasteboard.source",
];

/// Returns `true` when this UTI should be skipped when persisting representations to `BlobStore`.
#[must_use]
pub fn should_skip_uti(uti: &str, byte_len: usize) -> bool {
    if byte_len == 0 {
        return true;
    }
    if IGNORED_UTIS.iter().any(|&u| u.eq_ignore_ascii_case(uti)) {
        return true;
    }
    if uti.starts_with("dyn.") && byte_len < 64 {
        return true;
    }
    false
}

/// Maps an Apple UTI to a standard MIME type.
#[must_use]
pub fn uti_to_mime(uti: &str) -> &'static str {
    match uti {
        "public.utf8-plain-text"
        | "public.plain-text"
        | "public.text"
        | "com.apple.traditional-mac-plain-text"
        | "com.trolltech.anymime.text--plain" => "text/plain",
        "public.utf16-plain-text" | "public.utf16-external-plain-text" => {
            "text/plain;charset=utf-16"
        }
        "public.html" | "com.trolltech.anymime.text--html" => "text/html",
        "public.rtf" => "text/rtf",
        "com.apple.flat-rtfd" => "application/x-rtfd",
        "com.apple.webarchive" => "application/x-webarchive",
        "public.png" => "image/png",
        "public.jpeg" => "image/jpeg",
        "public.tiff" => "image/tiff",
        "public.heic" | "public.heif" => "image/heic",
        "org.webmproject.webp" | "public.webp" => "image/webp",
        "com.compuserve.gif" => "image/gif",
        "com.apple.icns" => "image/x-icns",
        "com.apple.uikit.image" => "image/png",
        "public.svg-image" => "image/svg+xml",
        "public.file-url" => "text/uri-list",
        "public.url" | "org.chromium.source-url" => "text/x-uri",
        _ => "application/octet-stream",
    }
}

/// Returns a preference rank for raster image UTIs so decodable formats (`public.png`,
/// `public.jpeg`) are chosen over Apple-private wrappers (`com.apple.uikit.image`) or HEIC when
/// multiple image representations coexist on one pasteboard item.
///
/// Higher rank wins; returns `0` for non-image UTIs.
#[must_use]
pub fn image_uti_priority(uti: &str) -> u8 {
    match uti {
        "public.png" => 7,
        "public.jpeg" => 6,
        "org.webmproject.webp" | "public.webp" => 5,
        "com.compuserve.gif" => 4,
        "public.tiff" => 3,
        "public.heic" | "public.heif" => 2,
        "com.apple.uikit.image" => 1,
        _ => 0,
    }
}

/// Returns `true` if the UTI carries a raster image representation.
#[must_use]
pub fn is_image_uti(uti: &str) -> bool {
    image_uti_priority(uti) > 0
}

/// Decodes a `public.utf8-plain-text` / `public.utf16-*` / MacRoman byte slice into UTF-8 text.
#[must_use]
pub fn decode_text_bytes(uti: &str, bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() {
        return None;
    }
    match uti {
        "public.utf16-plain-text" | "public.utf16-external-plain-text" => decode_utf16_bytes(bytes),
        _ => {
            let s = String::from_utf8_lossy(bytes).into_owned();
            if s.is_empty() { None } else { Some(s) }
        }
    }
}

fn decode_utf16_bytes(bytes: &[u8]) -> Option<String> {
    if bytes.len() < 2 {
        return None;
    }
    let (be, slice) = if bytes.starts_with(&[0xFE, 0xFF]) {
        (true, &bytes[2..])
    } else if bytes.starts_with(&[0xFF, 0xFE]) {
        (false, &bytes[2..])
    } else {
        (false, bytes)
    };
    let units: Vec<u16> = slice
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| {
            if be {
                u16::from_be_bytes(pair)
            } else {
                u16::from_le_bytes(pair)
            }
        })
        .collect();
    let s = String::from_utf16_lossy(&units);
    if s.is_empty() { None } else { Some(s) }
}

/// Decodes a `file:///...` URI into a clean local filesystem path (percent-decoding UTF-8 bytes).
#[must_use]
pub fn decode_file_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('\0');
    let without_scheme = trimmed
        .strip_prefix("file://localhost")
        .or_else(|| trimmed.strip_prefix("file://"))
        .unwrap_or(trimmed);
    percent_decode(without_scheme)
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

const fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_decodes_file_urls_cleanly() {
        assert_eq!(
            decode_file_url("file:///Users/micheal/My%20Docs/caf%C3%A9.pdf"),
            "/Users/micheal/My Docs/café.pdf"
        );
    }

    #[test]
    fn utf16_bom_decodes_cleanly() {
        let mut bytes = vec![0xFF, 0xFE];
        for unit in "hello".encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        assert_eq!(
            decode_text_bytes("public.utf16-external-plain-text", &bytes).as_deref(),
            Some("hello")
        );
    }

    #[test]
    fn image_priority_prefers_png_and_jpeg_over_uikit_and_heic() {
        assert!(image_uti_priority("public.png") > image_uti_priority("public.jpeg"));
        assert!(image_uti_priority("public.jpeg") > image_uti_priority("public.heic"));
        assert!(image_uti_priority("public.heic") > image_uti_priority("com.apple.uikit.image"));
        assert_eq!(image_uti_priority("public.utf8-plain-text"), 0);
    }
}
