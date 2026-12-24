//! Bidirectional MIME <-> Apple UTI mapping and `text/uri-list` parsing for Linux clipboards.

use crate::SHELF_INTERNAL_UTI;

/// Linux MIME type stamped alongside Shelf internal clipboard writes when supported.
pub(crate) const SHELF_INTERNAL_MIME: &str = "application/x-shelf-internal";

/// Canonical concealed UTI used by `shelf-core` privacy filtering.
pub(crate) const CONCEALED_UTI: &str = "org.nspasteboard.ConcealedType";

/// Returns `true` when `mime` marks sensitive/password-manager clipboard data on Linux
/// (KDE/Wayland `x-kde-passwordManagerHint`, 1Password/Bitwarden/KeePassXC hints).
#[must_use]
pub(crate) fn is_concealed_mime(mime: &str) -> bool {
    let lower = mime.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "x-kde-passwordmanagerhint"
            | "application/x-nspasteboard-concealed"
            | "org.nspasteboard.concealedtype"
            | "application/x-keepass-secret"
    )
}

/// Maps a Linux clipboard MIME type (or X11 target atom) to Shelf's canonical UTI.
#[must_use]
pub(crate) fn mime_to_uti(mime: &str) -> Option<&'static str> {
    let raw = mime.trim();
    if raw.eq_ignore_ascii_case(SHELF_INTERNAL_MIME) || raw == SHELF_INTERNAL_UTI {
        return Some(SHELF_INTERNAL_UTI);
    }
    if is_concealed_mime(raw) {
        return Some(CONCEALED_UTI);
    }
    let base = raw.split(';').next().unwrap_or(raw).trim();
    match base {
        "UTF8_STRING" | "STRING" | "TEXT" | "text/plain" => Some("public.utf8-plain-text"),
        "text/html" => Some("public.html"),
        "text/rtf" | "application/rtf" => Some("public.rtf"),
        "text/uri-list" | "x-special/gnome-copied-files" => Some("public.file-url"),
        "image/png" => Some("public.png"),
        "image/jpeg" | "image/jpg" => Some("public.jpeg"),
        "image/webp" => Some("org.webmproject.webp"),
        "image/gif" => Some("com.compuserve.gif"),
        "image/tiff" => Some("public.tiff"),
        "image/bmp" => Some("com.microsoft.bmp"),
        "image/svg+xml" => Some("public.svg-image"),
        _ => None,
    }
}

/// Maps a canonical Shelf UTI to a Linux clipboard MIME type for write-back.
#[must_use]
pub(crate) fn uti_to_mime(uti: &str) -> &'static str {
    match uti {
        "public.html" => "text/html",
        "public.rtf" => "text/rtf",
        "public.file-url" => "text/uri-list",
        "public.png" => "image/png",
        "public.jpeg" => "image/jpeg",
        "org.webmproject.webp" => "image/webp",
        "com.compuserve.gif" => "image/gif",
        "public.tiff" => "image/tiff",
        "com.microsoft.bmp" => "image/bmp",
        "public.svg-image" => "image/svg+xml",
        _ => "text/plain;charset=utf-8",
    }
}

/// Priority ranking for selecting which advertised MIME types to read (lower = higher priority).
#[must_use]
pub(crate) fn mime_read_priority(mime: &str) -> Option<u8> {
    let base = mime.split(';').next().unwrap_or(mime).trim();
    match base {
        "image/png" => Some(0),
        "image/jpeg" | "image/jpg" => Some(1),
        "image/webp" => Some(2),
        "image/gif" => Some(3),
        "image/svg+xml" => Some(4),
        "image/tiff" => Some(5),
        "image/bmp" => Some(6),
        "text/uri-list" => Some(10),
        "text/plain" if mime.to_ascii_lowercase().contains("utf-8") => Some(20),
        "UTF8_STRING" => Some(21),
        "text/plain" => Some(22),
        "text/html" => Some(30),
        "text/rtf" | "application/rtf" => Some(31),
        _ => None,
    }
}

/// Priority ranking when picking the single primary representation to write to Linux clipboards.
#[must_use]
pub(crate) fn uti_write_priority(uti: &str) -> u8 {
    match uti {
        "public.png" => 0,
        "public.jpeg" => 1,
        "org.webmproject.webp" => 2,
        "com.compuserve.gif" => 3,
        "public.svg-image" => 4,
        "public.file-url" => 5,
        "public.utf8-plain-text" | "public.plain-text" | "public.text" => 6,
        "public.url" => 7,
        "public.html" => 8,
        "public.rtf" => 9,
        _ => 20,
    }
}

/// Parses RFC 2483 `text/uri-list` payload into individual `file://` URIs (ignoring `#` comments).
#[must_use]
pub(crate) fn parse_uri_list(bytes: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(bytes);
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(ToOwned::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_common_linux_mimes_to_canonical_utis() {
        assert_eq!(
            mime_to_uti("text/plain;charset=utf-8"),
            Some("public.utf8-plain-text")
        );
        assert_eq!(mime_to_uti("UTF8_STRING"), Some("public.utf8-plain-text"));
        assert_eq!(mime_to_uti("image/png"), Some("public.png"));
        assert_eq!(mime_to_uti("text/uri-list"), Some("public.file-url"));
        assert_eq!(
            mime_to_uti("x-kde-passwordManagerHint"),
            Some(CONCEALED_UTI)
        );
        assert!(is_concealed_mime("x-kde-passwordManagerHint"));
    }

    #[test]
    fn parses_uri_list_ignoring_comments_and_blank_lines() {
        let raw =
            b"# copied files\r\nfile:///home/user/report.pdf\r\n\r\nfile:///home/user/img.png\r\n";
        let uris = parse_uri_list(raw);
        assert_eq!(
            uris,
            vec![
                "file:///home/user/report.pdf".to_owned(),
                "file:///home/user/img.png".to_owned(),
            ]
        );
    }
}
