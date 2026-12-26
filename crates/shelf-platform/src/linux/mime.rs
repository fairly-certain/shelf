//! MIME types on Linux clipboards, the Apple UTIs Shelf stores them under, and `text/uri-list`.

use shelf_protocol::formats::{
    PASTEBOARD_SOURCE_MIME, PASTEBOARD_SOURCE_UTI, SHELF_INTERNAL_MIME as CANONICAL_INTERNAL_MIME,
    SOURCE_URL_MIME, WEB_CUSTOM_DATA_MIME, WEB_CUSTOM_DATA_UTI, is_internal_format, mime_to_uti,
    sort_canonical_reps, uti_to_mime_opt,
};

use crate::SHELF_INTERNAL_UTI;
use crate::traits::is_concealed_uti;

/// Offered beside every clip Shelf writes, so no Shelf process records it again.
pub(crate) const SHELF_INTERNAL_MIME: &str = CANONICAL_INTERNAL_MIME;

/// Canonical concealed UTI used by `shelf-core` privacy filtering.
pub(crate) const CONCEALED_UTI: &str = "org.nspasteboard.ConcealedType";

pub(crate) const MIME_TEXT: &str = "text/plain;charset=utf-8";
pub(crate) const MIME_URI_LIST: &str = "text/uri-list";
/// How Files (Nautilus), Caja and Nemo mark copied files.
pub(crate) const MIME_GNOME_FILES: &str = "x-special/gnome-copied-files";

pub(crate) const UTI_TEXT: &str = "public.utf8-plain-text";
pub(crate) const UTI_FILE: &str = "public.file-url";
pub(crate) const UTI_URL: &str = "public.url";
/// What browsers call [`SOURCE_URL_UTI`](crate::SOURCE_URL_UTI) on Linux. From Chromium (`ui/base/clipboard/clipboard_constants.h`), and from Firefox
/// (`kURLPrivateMime`), which names the site and leaves the page out.
const SOURCE_URLS: [&str; 2] = [SOURCE_URL_MIME, "text/x-moz-url-priv"];

/// Encodings of one picture, best first. Apps offer the same picture in many of them, so only the
/// first one offered is read.
const PICTURES: &[(&str, &str)] = &[
    ("image/png", "public.png"),
    ("image/jpeg", "public.jpeg"),
    ("image/jpg", "public.jpeg"),
    ("image/webp", "public.webp"),
    ("image/gif", "com.compuserve.gif"),
    ("image/tiff", "public.tiff"),
    ("image/bmp", "com.microsoft.bmp"),
];

/// Formats that say something the others do not. Each one offered is read.
const DOCUMENTS: &[(&str, &str)] = &[
    ("text/html", "public.html"),
    ("text/rtf", "public.rtf"),
    ("application/rtf", "public.rtf"),
    ("image/svg+xml", "public.svg-image"),
    ("application/json", "public.json"),
    ("application/xml", "public.xml"),
    ("text/markdown", "net.daringfireball.markdown"),
    ("text/csv", "public.comma-separated-values-text"),
    (
        "text/tab-separated-values",
        "public.tab-separated-values-text",
    ),
    (WEB_CUSTOM_DATA_MIME, WEB_CUSTOM_DATA_UTI),
    (PASTEBOARD_SOURCE_MIME, PASTEBOARD_SOURCE_UTI),
];

/// Whether `mime` marks a password or throwaway copy: KDE's hint, which Linux password managers
/// use, or one of the macOS markers, which cross-platform apps may offer under the same name.
pub(crate) fn is_concealed(mime: &str) -> bool {
    let mime = mime.trim();
    is_concealed_uti(mime)
        || [
            "x-kde-passwordManagerHint",
            "application/x-nspasteboard-concealed",
            "application/x-nspasteboard-transient",
            "application/x-keepass-secret",
        ]
        .iter()
        .any(|marker| mime.eq_ignore_ascii_case(marker))
}

/// Whether `mime` marks a clip that Shelf itself wrote.
pub(crate) fn is_internal(mime: &str) -> bool {
    is_internal_format(mime) || mime == SHELF_INTERNAL_UTI
}

pub(crate) fn is_plain_text(mime: &str) -> bool {
    if matches!(mime, "UTF8_STRING" | "STRING" | "TEXT") {
        return true;
    }
    let mut parts = mime.split(';').map(str::trim);
    parts
        .next()
        .is_some_and(|base| base.eq_ignore_ascii_case("text/plain"))
        && parts.all(|param| match param.split_once('=') {
            Some((key, value)) if key.trim().eq_ignore_ascii_case("charset") => {
                value.trim_matches('"').eq_ignore_ascii_case("utf-8")
            }
            _ => true,
        })
}

/// Chooses which of the `offered` types to read, as `(type to ask for, UTI to store)`, in
/// canonical deterministic order (HTML/RTF -> plain text -> images -> other -> metadata).
pub(crate) fn formats_to_read(offered: &[String]) -> Vec<(String, &'static str)> {
    // Rune will not ask for a type with a space in its name (`text/html; charset=utf-8`), so
    // another spelling goes first.
    let find = |mime: &str| {
        offered
            .iter()
            .filter(|o| {
                o.split(';')
                    .next()
                    .is_some_and(|base| base.trim().eq_ignore_ascii_case(mime))
            })
            .min_by_key(|o| o.contains(' '))
    };
    let mut wanted: Vec<(String, &'static str)> = Vec::new();
    if let Some(uris) = find(MIME_URI_LIST) {
        wanted.push((uris.clone(), UTI_FILE));
    }
    if let Some((mime, uti)) = PICTURES.iter().find_map(|&(m, uti)| Some((find(m)?, uti))) {
        wanted.push((mime.clone(), uti));
    }
    if offered.iter().any(|mime| is_plain_text(mime)) {
        wanted.push((MIME_TEXT.to_owned(), UTI_TEXT));
    }
    for &(mime, uti) in DOCUMENTS {
        if let Some(mime) = find(mime)
            && !wanted.iter().any(|&(_, seen)| seen == uti)
        {
            wanted.push((mime.clone(), uti));
        }
    }
    // Also preserve exact canonical names for any known custom/metadata format offered by MIME.
    for offer in offered {
        if is_concealed(offer)
            || is_internal(offer)
            || source_url_type(std::slice::from_ref(offer)).is_some()
            || (offer
                .split(';')
                .next()
                .is_some_and(|base| base.trim().eq_ignore_ascii_case("text/plain"))
                && !is_plain_text(offer))
        {
            continue;
        }
        if let Some(uti) = mime_to_uti(offer)
            && uti != UTI_FILE
            && uti != UTI_TEXT
            && !PICTURES.iter().any(|&(_, p)| p == uti)
            && !wanted.iter().any(|&(_, seen)| seen == uti)
        {
            wanted.push((offer.clone(), uti));
        }
    }
    sort_canonical_reps(&mut wanted, |&(_, uti)| uti);
    wanted
}

/// The type to ask for the address of the page this was copied from, if a browser `offered` it.
pub(crate) fn source_url_type(offered: &[String]) -> Option<&str> {
    let mut names = SOURCE_URLS.into_iter();
    names.find(|name| offered.iter().any(|o| o == name))
}

/// The address in what a browser gave for [`source_url_type`]. Firefox writes UTF-16.
pub(crate) fn decode_source_url(bytes: &[u8]) -> String {
    let is_utf16 = bytes.len().is_multiple_of(2) && bytes.get(1) == Some(&0);
    if is_utf16 {
        let units = bytes.as_chunks::<2>().0.iter();
        String::from_utf16_lossy(&units.map(|u| u16::from_le_bytes(*u)).collect::<Vec<_>>())
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

/// How much of a text GNOME keeps after its app has closed. It cuts off the rest.
pub(crate) const KEPT_TEXT_BYTES: usize = 4 * 1024 * 1024;

/// The type GNOME asks for, to keep after the app that `offered` it has closed. It keeps one: text if
/// there is any, or else a picture.
pub(crate) fn kept_type(offered: &[String]) -> Option<&String> {
    let text = |name: &&String| is_plain_text(name);
    offered
        .iter()
        .find(|name| *name == "UTF8_STRING")
        .or_else(|| offered.iter().find(|name| *name == MIME_TEXT))
        .or_else(|| offered.iter().find(text))
        .or_else(|| {
            let kept = ["svg+xml", "png", "webp", "jpeg", "gif", "bmp", "tiff"];
            kept.iter().find_map(|kind| {
                let is_kept = |name: &&String| name.strip_prefix("image/") == Some(kind);
                offered.iter().find(is_kept)
            })
        })
}

/// The type Linux apps know a stored UTI by. `org.nspasteboard.ConcealedType` maps to KDE's
/// password-manager hint so Wayland/X11 clipboard managers suppress the write. Returns `None` for
/// other markers and formats that only mean something on macOS, and for files, links and plain text,
/// which are assembled separately.
pub(crate) fn mime_for_uti(uti: &str) -> Option<&str> {
    if uti.eq_ignore_ascii_case(CONCEALED_UTI) {
        return Some("x-kde-passwordManagerHint");
    }
    if is_concealed(uti) || is_internal(uti) {
        return None;
    }
    uti_to_mime_opt(uti).or_else(|| {
        // A clip first copied on Linux may be stored under its MIME type.
        uti.contains('/').then_some(uti)
    })
}

/// The entries of a `text/uri-list` (RFC 2483), without comments.
pub(crate) fn parse_uri_list(bytes: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(bytes)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(ToOwned::to_owned)
        .collect()
}

/// The local path in a `file://` address, for apps that paste files as text.
pub(crate) fn path_from_file_url(url: &str) -> Option<String> {
    let rest = url.strip_prefix("file://")?;
    let path = rest.get(rest.find('/')?..)?.as_bytes();
    let mut out = Vec::with_capacity(path.len());
    let mut i = 0;
    while i < path.len() {
        let escaped = (path[i] == b'%')
            .then(|| path.get(i + 1..i + 3))
            .flatten()
            .and_then(|hex| std::str::from_utf8(hex).ok())
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        out.push(escaped.unwrap_or(path[i]));
        i += if escaped.is_some() { 3 } else { 1 };
    }
    Some(String::from_utf8_lossy(&out).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offered(types: &[&str]) -> Vec<String> {
        types.iter().map(|t| (*t).to_owned()).collect()
    }

    #[test]
    fn reads_one_picture_encoding_and_every_text_form_in_canonical_order() {
        let picked = formats_to_read(&offered(&[
            "image/bmp",
            "image/png",
            "image/tiff",
            "text/html",
            "text/rtf",
            "UTF8_STRING",
            "text/plain",
            "chromium/x-web-custom-data",
            "application/x-nspasteboard-source",
            "application/x-private",
        ]));
        let utis: Vec<_> = picked.iter().map(|&(_, uti)| uti).collect();
        assert_eq!(
            utis,
            [
                "public.html",
                "public.rtf",
                UTI_TEXT,
                "public.png",
                WEB_CUSTOM_DATA_UTI,
                PASTEBOARD_SOURCE_UTI,
            ]
        );
    }

    #[test]
    fn text_in_another_charset_is_not_utf8_text() {
        assert!(formats_to_read(&offered(&["text/plain;charset=utf-16"])).is_empty());
        assert_eq!(
            formats_to_read(&offered(&["text/plain; charset=\"UTF-8\""])).len(),
            1
        );
    }

    #[test]
    fn every_standard_secret_and_throwaway_marker_is_known() {
        for marker in crate::traits::CONCEALED_UTIS.iter().copied().chain([
            "x-kde-passwordManagerHint",
            "application/x-nspasteboard-concealed",
            "application/x-nspasteboard-transient",
            "application/x-keepass-secret",
        ]) {
            assert!(is_concealed(marker), "{marker}");
        }
        assert!(!is_concealed("text/plain"));
    }

    #[test]
    fn a_type_name_with_a_space_gives_way_to_one_without() {
        let html = formats_to_read(&offered(&["text/html; charset=utf-8", "text/html"]));
        assert_eq!(html, [("text/html".to_owned(), "public.html")]);
    }

    #[test]
    fn concealed_uti_maps_to_kde_password_manager_hint() {
        assert_eq!(
            mime_for_uti("org.nspasteboard.ConcealedType"),
            Some("x-kde-passwordManagerHint")
        );
        assert_eq!(
            mime_for_uti("org.nspasteboard.concealedtype"),
            Some("x-kde-passwordManagerHint")
        );
        assert_eq!(mime_for_uti("org.nspasteboard.TransientType"), None);
        assert_eq!(mime_for_uti(SHELF_INTERNAL_UTI), None);
    }

    #[test]
    fn mac_only_formats_have_no_linux_type() {
        assert_eq!(mime_for_uti("org.chromium.source-url"), None);
        assert_eq!(mime_for_uti("com.apple.webarchive"), None);
        assert_eq!(mime_for_uti("public.html"), Some("text/html"));
        assert_eq!(
            mime_for_uti(WEB_CUSTOM_DATA_UTI),
            Some(WEB_CUSTOM_DATA_MIME)
        );
        assert_eq!(
            mime_for_uti(PASTEBOARD_SOURCE_UTI),
            Some(PASTEBOARD_SOURCE_MIME)
        );
    }

    #[test]
    fn file_urls_decode_to_paths() {
        assert_eq!(
            path_from_file_url("file:///tmp/a%20b/%C3%A9.txt").as_deref(),
            Some("/tmp/a b/é.txt")
        );
        assert_eq!(
            path_from_file_url("file://host/tmp/100%").as_deref(),
            Some("/tmp/100%")
        );
        assert_eq!(path_from_file_url("https://example.com"), None);
    }
}
