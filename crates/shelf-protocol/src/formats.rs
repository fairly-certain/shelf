//! Canonical bidirectional UTI <-> MIME registry, textuality rules, and deterministic
//! representation ordering shared across platform capture, storage ingest, and CLI/MCP surfaces.

/// One canonical clipboard format mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CanonicalFormat {
    /// Canonical Apple Uniform Type Identifier.
    pub uti: &'static str,
    /// Canonical MIME type.
    pub mime: &'static str,
    /// Preferred export file extension (without leading dot).
    pub extension: &'static str,
    /// Whether this format is safe to return inline as UTF-8/UTF-16 text.
    pub is_textual: bool,
    /// Deterministic ordering rank (lower comes first; internal markers are always 255).
    pub rank: u8,
}

/// Internal marker UTI stamped by Shelf when writing to the live clipboard.
pub const SHELF_INTERNAL_UTI: &str = "dev.fairlycertain.shelf.internal";
/// Internal marker MIME stamped on Linux clipboards.
pub const SHELF_INTERNAL_MIME: &str = "application/x-shelf-internal";
/// Browser page-origin metadata UTI.
pub const SOURCE_URL_UTI: &str = "org.chromium.source-url";
/// Browser page-origin metadata MIME on Linux.
pub const SOURCE_URL_MIME: &str = "chromium/x-source-url";
/// Chromium web custom data UTI (preserves VS Code language metadata and editor annotations).
pub const WEB_CUSTOM_DATA_UTI: &str = "org.chromium.web-custom-data";
/// Chromium web custom data MIME on Linux.
pub const WEB_CUSTOM_DATA_MIME: &str = "chromium/x-web-custom-data";
/// nspasteboard.org source bundle marker UTI.
pub const PASTEBOARD_SOURCE_UTI: &str = "org.nspasteboard.source";
/// Linux MIME equivalent for nspasteboard.org source marker.
pub const PASTEBOARD_SOURCE_MIME: &str = "application/x-nspasteboard-source";
/// Immutable multi-artefact bundle manifest UTI (non-textual; conforms to `public.data`).
pub const HANDFUL_UTI: &str = "dev.fairlycertain.shelf.handful";
/// Canonical MIME type for a Shelf Handful manifest.
pub const HANDFUL_MIME: &str = "application/vnd.shelf.handful+json";

/// Canonical format table. When multiple rows share a MIME type, the first row is the canonical
/// UTI stored by Shelf. Order is files -> HTML/RTF -> UTF-8 plain -> structured text -> images ->
/// URLs -> containers -> metadata -> internal marker last.
pub const CANONICAL_FORMATS: &[CanonicalFormat] = &[
    CanonicalFormat {
        uti: "public.file-url",
        mime: "text/uri-list",
        extension: "txt",
        is_textual: true,
        rank: 0,
    },
    CanonicalFormat {
        uti: "public.html",
        mime: "text/html",
        extension: "html",
        is_textual: true,
        rank: 1,
    },
    CanonicalFormat {
        uti: "public.rtf",
        mime: "text/rtf",
        extension: "rtf",
        is_textual: true,
        rank: 2,
    },
    CanonicalFormat {
        uti: "public.utf8-plain-text",
        mime: "text/plain",
        extension: "txt",
        is_textual: true,
        rank: 20,
    },
    CanonicalFormat {
        uti: "public.utf16-plain-text",
        mime: "text/plain;charset=utf-16",
        extension: "txt",
        is_textual: true,
        rank: 22,
    },
    CanonicalFormat {
        uti: "public.json",
        mime: "application/json",
        extension: "json",
        is_textual: true,
        rank: 25,
    },
    CanonicalFormat {
        uti: "public.xml",
        mime: "application/xml",
        extension: "xml",
        is_textual: true,
        rank: 26,
    },
    CanonicalFormat {
        uti: "net.daringfireball.markdown",
        mime: "text/markdown",
        extension: "md",
        is_textual: true,
        rank: 27,
    },
    CanonicalFormat {
        uti: "public.css",
        mime: "text/css",
        extension: "css",
        is_textual: true,
        rank: 28,
    },
    CanonicalFormat {
        uti: "public.comma-separated-values-text",
        mime: "text/csv",
        extension: "csv",
        is_textual: true,
        rank: 29,
    },
    CanonicalFormat {
        uti: "public.tab-separated-values-text",
        mime: "text/tab-separated-values",
        extension: "tsv",
        is_textual: true,
        rank: 30,
    },
    CanonicalFormat {
        uti: "public.png",
        mime: "image/png",
        extension: "png",
        is_textual: false,
        rank: 40,
    },
    CanonicalFormat {
        uti: "public.jpeg",
        mime: "image/jpeg",
        extension: "jpg",
        is_textual: false,
        rank: 41,
    },
    CanonicalFormat {
        uti: "public.webp",
        mime: "image/webp",
        extension: "webp",
        is_textual: false,
        rank: 42,
    },
    CanonicalFormat {
        uti: "org.webmproject.webp",
        mime: "image/webp",
        extension: "webp",
        is_textual: false,
        rank: 43,
    },
    CanonicalFormat {
        uti: "com.compuserve.gif",
        mime: "image/gif",
        extension: "gif",
        is_textual: false,
        rank: 44,
    },
    CanonicalFormat {
        uti: "public.tiff",
        mime: "image/tiff",
        extension: "tiff",
        is_textual: false,
        rank: 45,
    },
    CanonicalFormat {
        uti: "public.heic",
        mime: "image/heic",
        extension: "heic",
        is_textual: false,
        rank: 46,
    },
    CanonicalFormat {
        uti: "com.microsoft.bmp",
        mime: "image/bmp",
        extension: "bmp",
        is_textual: false,
        rank: 47,
    },
    CanonicalFormat {
        uti: "public.svg-image",
        mime: "image/svg+xml",
        extension: "svg",
        is_textual: true,
        rank: 48,
    },
    CanonicalFormat {
        uti: "public.avif",
        mime: "image/avif",
        extension: "avif",
        is_textual: false,
        rank: 49,
    },
    CanonicalFormat {
        uti: "public.url",
        mime: "text/x-uri",
        extension: "txt",
        is_textual: true,
        rank: 61,
    },
    CanonicalFormat {
        uti: "com.adobe.pdf",
        mime: "application/pdf",
        extension: "pdf",
        is_textual: false,
        rank: 65,
    },
    CanonicalFormat {
        uti: "public.zip-archive",
        mime: "application/zip",
        extension: "zip",
        is_textual: false,
        rank: 66,
    },
    CanonicalFormat {
        uti: WEB_CUSTOM_DATA_UTI,
        mime: WEB_CUSTOM_DATA_MIME,
        extension: "bin",
        is_textual: false,
        rank: 85,
    },
    CanonicalFormat {
        uti: HANDFUL_UTI,
        mime: HANDFUL_MIME,
        extension: "json",
        is_textual: false,
        rank: 88,
    },
    CanonicalFormat {
        uti: PASTEBOARD_SOURCE_UTI,
        mime: PASTEBOARD_SOURCE_MIME,
        extension: "txt",
        is_textual: true,
        rank: 90,
    },
    CanonicalFormat {
        uti: SOURCE_URL_UTI,
        mime: SOURCE_URL_MIME,
        extension: "txt",
        is_textual: true,
        rank: 91,
    },
    CanonicalFormat {
        uti: "public.data",
        mime: "application/octet-stream",
        extension: "bin",
        is_textual: false,
        rank: 95,
    },
    CanonicalFormat {
        uti: SHELF_INTERNAL_UTI,
        mime: SHELF_INTERNAL_MIME,
        extension: "bin",
        is_textual: false,
        rank: 255,
    },
];

/// Returns `true` when `name` is Shelf's internal clipboard marker (either UTI or MIME form).
#[must_use]
pub fn is_internal_format(name: &str) -> bool {
    let trimmed = name.trim();
    trimmed == SHELF_INTERNAL_UTI || trimmed.eq_ignore_ascii_case(SHELF_INTERNAL_MIME)
}

/// Maps an Apple UTI to a canonical MIME type, falling back to `application/octet-stream`.
#[must_use]
pub fn uti_to_mime(uti: &str) -> &'static str {
    uti_to_mime_opt(uti).unwrap_or(match uti {
        SOURCE_URL_UTI => "text/x-uri",
        SHELF_INTERNAL_UTI => SHELF_INTERNAL_MIME,
        _ => "application/octet-stream",
    })
}

/// Maps an Apple UTI to a Linux-writable MIME type. Returns `None` for macOS-only formats,
/// `SOURCE_URL_UTI` (never written to other apps), and Shelf's internal marker (appended last).
#[must_use]
pub fn uti_to_mime_opt(uti: &str) -> Option<&'static str> {
    match uti {
        SOURCE_URL_UTI | SHELF_INTERNAL_UTI | "com.apple.webarchive" => None,
        "public.plain-text" | "public.text" | "public.source-code" => Some("text/plain"),
        "public.utf16-external-plain-text" => Some("text/plain;charset=utf-16"),
        "public.heif" => Some("image/heic"),
        _ => CANONICAL_FORMATS
            .iter()
            .find(|entry| entry.uti == uti)
            .map(|entry| entry.mime),
    }
}

/// Maps a MIME type (stripping parameters such as `;charset=utf-8` unless UTF-16) to its
/// canonical Apple UTI.
#[must_use]
pub fn mime_to_uti(mime: &str) -> Option<&'static str> {
    let trimmed = mime.trim();
    if trimmed.eq_ignore_ascii_case("text/plain;charset=utf-16")
        || trimmed.eq_ignore_ascii_case("text/plain; charset=utf-16")
    {
        return Some("public.utf16-plain-text");
    }
    let base = trimmed.split(';').next().unwrap_or_default().trim();
    match base.to_ascii_lowercase().as_str() {
        "image/jpg" => Some("public.jpeg"),
        "application/rtf" => Some("public.rtf"),
        "text/plain" => Some("public.utf8-plain-text"),
        "text/uri-list" => Some("public.file-url"),
        "text/x-uri" => Some("public.url"),
        "text/x-moz-url-priv" => Some(SOURCE_URL_UTI),
        other => CANONICAL_FORMATS
            .iter()
            .find(|entry| entry.mime.eq_ignore_ascii_case(other))
            .map(|entry| entry.uti),
    }
}

/// Returns the export file extension (without leading dot) for a UTI.
#[must_use]
pub fn extension_for_uti(uti: &str) -> &'static str {
    match uti {
        "public.plain-text" | "public.text" | "public.source-code" => "txt",
        "public.utf16-external-plain-text" => "txt",
        "public.heif" => "heic",
        _ => CANONICAL_FORMATS
            .iter()
            .find(|entry| entry.uti == uti)
            .map_or("bin", |entry| entry.extension),
    }
}

/// Returns the canonical static format name if `given` is a recognised UTI or MIME type.
/// Keeps untrusted app-chosen type names from being echoed back as Shelf's own prose.
#[must_use]
pub fn known_format_name(given: &str) -> Option<&'static str> {
    let trimmed = given.trim();
    CANONICAL_FORMATS
        .iter()
        .flat_map(|entry| [entry.uti, entry.mime])
        .find(|known| *known == trimmed)
}

/// Returns `true` when `mime` represents text/markup/structured text (including `+json` and `+xml`
/// suffixes such as `application/vnd.api+json` or `application/atom+xml`).
#[must_use]
pub fn is_textual_mime(mime: &str) -> bool {
    let base = mime
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if base == HANDFUL_MIME {
        return false;
    }
    base.starts_with("text/")
        || matches!(
            base.as_str(),
            "application/json" | "application/xml" | "image/svg+xml" | PASTEBOARD_SOURCE_MIME
        )
        || base.ends_with("+json")
        || base.ends_with("+xml")
        || (base.starts_with("application/") && base.contains("javascript"))
}

/// Returns the deterministic representation ordering rank for a UTI or MIME type.
/// Order: HTML/RTF (0..19) -> plain/structured text (20..39) -> images (40..59)
/// -> files/URLs/containers (60..79) -> other/custom (80..89) -> metadata (90..94)
/// -> internal markers (255).
#[must_use]
pub fn canonical_rep_rank(uti_or_mime: &str) -> u8 {
    if is_internal_format(uti_or_mime) {
        return 255;
    }
    match uti_or_mime {
        "public.plain-text" | "public.text" | "public.source-code" => 21,
        "public.utf16-external-plain-text" => 23,
        "public.heif" => 46,
        _ => CANONICAL_FORMATS
            .iter()
            .find(|entry| entry.uti == uti_or_mime)
            .or_else(|| {
                let base = uti_or_mime.split(';').next().unwrap_or_default().trim();
                CANONICAL_FORMATS
                    .iter()
                    .find(|entry| entry.mime.eq_ignore_ascii_case(base))
            })
            .map_or(80, |entry| entry.rank),
    }
}

/// Stably sorts `reps` into canonical order (`files -> HTML/RTF -> plain -> images -> other -> metadata -> internal`).
pub fn sort_canonical_reps<T>(reps: &mut [T], uti_of: impl Fn(&T) -> &str) {
    reps.sort_by(|a, b| {
        let ua = uti_of(a);
        let ub = uti_of(b);
        canonical_rep_rank(ua)
            .cmp(&canonical_rep_rank(ub))
            .then_with(|| ua.cmp(ub))
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_uti_mime_round_trips_and_aliases() {
        assert_eq!(uti_to_mime("public.html"), "text/html");
        assert_eq!(mime_to_uti("text/html; charset=utf-8"), Some("public.html"));
        assert_eq!(mime_to_uti("image/jpg"), Some("public.jpeg"));
        assert_eq!(mime_to_uti("application/rtf"), Some("public.rtf"));
        assert_eq!(
            mime_to_uti("text/plain;charset=utf-8"),
            Some("public.utf8-plain-text")
        );
        assert_eq!(
            mime_to_uti("text/plain;charset=utf-16"),
            Some("public.utf16-plain-text")
        );
        assert_eq!(mime_to_uti(WEB_CUSTOM_DATA_MIME), Some(WEB_CUSTOM_DATA_UTI));
        assert_eq!(
            mime_to_uti(PASTEBOARD_SOURCE_MIME),
            Some(PASTEBOARD_SOURCE_UTI)
        );
        assert_eq!(uti_to_mime_opt(SOURCE_URL_UTI), None);
        assert_eq!(uti_to_mime_opt("com.apple.webarchive"), None);
        assert_eq!(uti_to_mime_opt(SHELF_INTERNAL_UTI), None);
        assert_eq!(extension_for_uti("public.jpeg"), "jpg");
        assert_eq!(extension_for_uti("org.unknown.custom"), "bin");
    }

    #[test]
    fn textual_mime_recognises_structured_suffixes() {
        assert!(is_textual_mime("text/plain;charset=utf-8"));
        assert!(is_textual_mime("application/json"));
        assert!(is_textual_mime("application/vnd.api+json"));
        assert!(is_textual_mime("application/atom+xml; charset=utf-8"));
        assert!(is_textual_mime("image/svg+xml"));
        assert!(!is_textual_mime("image/png"));
        assert!(!is_textual_mime("application/octet-stream"));
        assert!(!is_textual_mime("application/pdf"));
        assert!(!is_textual_mime(HANDFUL_MIME));
    }

    #[test]
    fn canonical_order_places_html_rtf_plain_image_other_internal() {
        let mut reps = vec![
            SHELF_INTERNAL_UTI,
            WEB_CUSTOM_DATA_UTI,
            "public.png",
            "public.utf8-plain-text",
            "public.rtf",
            "public.html",
            PASTEBOARD_SOURCE_UTI,
            "com.example.custom",
        ];
        sort_canonical_reps(&mut reps, |u| u);
        assert_eq!(
            reps,
            vec![
                "public.html",
                "public.rtf",
                "public.utf8-plain-text",
                "public.png",
                "com.example.custom",
                WEB_CUSTOM_DATA_UTI,
                PASTEBOARD_SOURCE_UTI,
                SHELF_INTERNAL_UTI,
            ]
        );
    }
}
