//! What a payload is: file signatures, MIME types and Apple type identifiers (UTIs).

use shelf_core::WireErrorCode;
use shelf_store::RawRepresentation;

use crate::ops::CmdError;

const PLAIN_TEXT: &str = "public.utf8-plain-text";
const UTF16_TEXT: &str = "public.utf16-plain-text";
const BINARY: &str = "public.data";

/// `(UTI, MIME, extension)`. The first row for a MIME type is the one Shelf stores.
const TYPES: &[(&str, &str, &str)] = &[
    (PLAIN_TEXT, "text/plain", "txt"),
    ("public.html", "text/html", "html"),
    ("public.rtf", "text/rtf", "rtf"),
    ("public.json", "application/json", "json"),
    ("public.xml", "application/xml", "xml"),
    ("public.svg-image", "image/svg+xml", "svg"),
    ("public.png", "image/png", "png"),
    ("public.jpeg", "image/jpeg", "jpg"),
    ("public.webp", "image/webp", "webp"),
    ("org.webmproject.webp", "image/webp", "webp"),
    ("com.compuserve.gif", "image/gif", "gif"),
    ("public.tiff", "image/tiff", "tiff"),
    ("public.heic", "image/heic", "heic"),
    ("com.adobe.pdf", "application/pdf", "pdf"),
    ("public.zip-archive", "application/zip", "zip"),
    (UTF16_TEXT, "text/plain;charset=utf-16", "txt"),
    ("public.url", "text/uri-list", "txt"),
    ("public.file-url", "text/uri-list", "txt"),
    (BINARY, "application/octet-stream", "bin"),
];

/// Text formats a file name is trusted for. Their bytes look like any other text.
const TEXT_BY_NAME: &[(&str, &str)] = &[
    ("html", "public.html"),
    ("htm", "public.html"),
    ("svg", "public.svg-image"),
    ("rtf", "public.rtf"),
];

/// File extension for a UTI.
#[must_use]
pub fn extension(uti: &str) -> &'static str {
    TYPES
        .iter()
        .find(|(known, ..)| *known == uti)
        .map_or("bin", |(_, _, ext)| ext)
}

/// A clip's format (UTI or MIME type) as Shelf may repeat it in its own words. The app that copied
/// chose the name, and even one without spaces can read as an instruction, so only names Shelf
/// knows are repeated. `shelf get --meta` shows the others, as part of the clip.
#[must_use]
pub fn type_name(given: &str) -> &'static str {
    TYPES
        .iter()
        .flat_map(|(uti, mime, _)| [*uti, *mime])
        .find(|known| *known == given)
        .unwrap_or("another format")
}

/// Accepts a MIME type (`image/png`) or a UTI (`public.png`) and returns the UTI.
pub fn resolve_type(given: &str) -> Result<&str, CmdError> {
    let given = given.trim();
    if !given.contains('/') && given.contains('.') {
        return Ok(given);
    }
    let mime = given.split(';').next().unwrap_or_default().trim();
    TYPES
        .iter()
        .find(|(_, known, _)| known.eq_ignore_ascii_case(mime))
        .map(|(uti, ..)| *uti)
        .ok_or_else(|| {
            let mut known: Vec<&str> = TYPES.iter().map(|(_, mime, _)| *mime).collect();
            known.dedup();
            CmdError::new(
                WireErrorCode::InvalidArgument,
                format!("unknown type {given}; use one of {}", known.join(", ")),
            )
        })
}

/// Names a payload from its first bytes.
fn signature(bytes: &[u8]) -> Option<&'static str> {
    let at =
        |offset: usize, magic: &[u8]| bytes.get(offset..).is_some_and(|b| b.starts_with(magic));
    if at(0, b"\x89PNG\r\n\x1a\n") {
        Some("public.png")
    } else if at(0, b"\xff\xd8\xff") {
        Some("public.jpeg")
    } else if at(0, b"GIF87a") || at(0, b"GIF89a") {
        Some("com.compuserve.gif")
    } else if at(0, b"RIFF") && at(8, b"WEBP") {
        Some("public.webp")
    } else if at(0, b"II\x2a\0") || at(0, b"MM\0\x2a") {
        Some("public.tiff")
    } else if at(4, b"ftyphei") || at(4, b"ftyphev") || at(4, b"ftypmif1") {
        Some("public.heic")
    } else if at(0, b"%PDF-") {
        Some("com.adobe.pdf")
    } else if at(0, b"PK\x03\x04") {
        Some("public.zip-archive")
    } else {
        None
    }
}

fn is_utf16(bytes: &[u8]) -> bool {
    bytes.len().is_multiple_of(2)
        && (bytes.starts_with(b"\xff\xfe") || bytes.starts_with(b"\xfe\xff"))
}

/// Turns bytes into what Shelf stores for them.
///
/// `declared` is a UTI from the caller and wins unless the bytes are plainly something else.
/// HTML, SVG, JSON and XML also get a plain-text form, so they can be searched, previewed and
/// pasted into an editor.
pub fn representations(
    bytes: Vec<u8>,
    declared: Option<&str>,
    file_name: Option<&str>,
) -> Result<Vec<RawRepresentation>, CmdError> {
    if bytes.is_empty() {
        return Err(CmdError::new(
            WireErrorCode::InvalidArgument,
            "nothing to store: the content is empty",
        ));
    }
    let found = signature(&bytes);
    let is_text = found.is_none() && std::str::from_utf8(&bytes).is_ok();
    let uti = match (declared, found) {
        (Some(declared), Some(found)) if extension(declared) != extension(found) => {
            let known = TYPES
                .iter()
                .any(|(uti, ..)| *uti == declared && *uti != BINARY);
            if known {
                return Err(CmdError::new(
                    WireErrorCode::InvalidArgument,
                    format!("the type says {declared} but the content is {found}"),
                ));
            }
            declared
        }
        (Some(declared), _) => declared,
        (None, Some(found)) => found,
        (None, None) if is_text => file_name
            .and_then(|name| name.rsplit_once('.'))
            .and_then(|(_, ext)| {
                TEXT_BY_NAME
                    .iter()
                    .find(|(known, _)| known.eq_ignore_ascii_case(ext))
            })
            .map_or(PLAIN_TEXT, |(_, uti)| uti),
        (None, None) if is_utf16(&bytes) => UTF16_TEXT,
        (None, None) => BINARY,
    }
    .to_owned();

    let also_plain = is_text
        && matches!(
            uti.as_str(),
            "public.html" | "public.svg-image" | "public.json" | "public.xml"
        );
    let plain = also_plain.then(|| RawRepresentation {
        uti: PLAIN_TEXT.to_owned(),
        bytes: bytes.clone(),
    });
    let mut out = vec![RawRepresentation { uti, bytes }];
    out.extend(plain);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utis(bytes: &[u8], declared: Option<&str>, name: Option<&str>) -> Vec<String> {
        representations(bytes.to_vec(), declared, name)
            .unwrap()
            .into_iter()
            .map(|r| r.uti)
            .collect()
    }

    #[test]
    fn content_decides_the_type_and_names_only_break_ties_between_text_formats() {
        assert_eq!(
            utis(b"\x89PNG\r\n\x1a\nrest", None, Some("lie.txt")),
            ["public.png"]
        );
        assert_eq!(utis(b"%PDF-1.7", None, None), ["com.adobe.pdf"]);
        assert_eq!(utis(b"fn main() {}", None, Some("main.rs")), [PLAIN_TEXT]);
        assert_eq!(utis(b"\0\xff\x01", None, None), [BINARY]);
        assert_eq!(utis(b"\xff\xfeh\0i\0", None, None), [UTF16_TEXT]);
        assert_eq!(
            utis(b"<p>hi</p>", None, Some("a.HTML")),
            ["public.html", PLAIN_TEXT]
        );
        assert_eq!(
            utis(b"<p>hi</p>", Some("public.html"), None),
            ["public.html", PLAIN_TEXT]
        );
        assert_eq!(
            utis(b"\x89PNG\r\n\x1a\n", Some("com.example.own"), None),
            ["com.example.own"]
        );
        assert!(representations(b"%PDF-1.7".to_vec(), Some("public.png"), None).is_err());
        assert!(representations(Vec::new(), None, None).is_err());
    }

    #[test]
    fn types_are_accepted_as_mime_or_uti() {
        assert_eq!(resolve_type("image/PNG").unwrap(), "public.png");
        assert_eq!(
            resolve_type("text/plain; charset=utf-8").unwrap(),
            PLAIN_TEXT
        );
        assert_eq!(resolve_type("com.figma.x").unwrap(), "com.figma.x");
        assert!(
            resolve_type("png")
                .unwrap_err()
                .message
                .contains("image/png")
        );
    }
}
