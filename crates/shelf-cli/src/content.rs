//! What a payload is: file signatures, MIME types and Apple type identifiers (UTIs). And what a
//! stored clip puts on this device's clipboard, for the app and the commands alike.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use shelf_core::WireErrorCode;
use shelf_platform::{ClipboardRepresentation, SHELF_INTERNAL_UTI};
use shelf_protocol::{ClipItem, ItemDetails, ItemPresence, RepresentationMeta};
use shelf_store::{RawRepresentation, SOURCE_URL_UTI, ShelfStore, StoreError, ingest::decode_text};

use crate::ops::CmdError;

pub(crate) const PLAIN_TEXT: &str = "public.utf8-plain-text";
pub(crate) const FILE_URL: &str = "public.file-url";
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

const PLAIN_TEXTS: [&str; 5] = [
    PLAIN_TEXT,
    "public.plain-text",
    "public.text",
    UTF16_TEXT,
    "public.utf16-external-plain-text",
];
/// Addresses that read as text when there is nothing better.
const ADDRESSES: [&str; 2] = ["public.url", FILE_URL];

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

#[must_use]
pub fn is_plain_text(uti: &str) -> bool {
    PLAIN_TEXTS.contains(&uti)
}

/// The representation that reads as text, preferring real text over an address.
pub fn plain_text_of<'a>(
    reps: impl IntoIterator<Item = &'a RepresentationMeta>,
) -> Option<&'a RepresentationMeta> {
    let rank = |uti: &str| {
        let mut known = PLAIN_TEXTS.iter().chain(&ADDRESSES);
        known.position(|u| *u == uti)
    };
    reps.into_iter()
        .filter_map(|rep| Some((rank(&rep.uti)?, rep)))
        .min_by_key(|(rank, _)| *rank)
        .map(|(_, rep)| rep)
}

/// Why a clip cannot go on the clipboard.
#[derive(Debug)]
pub enum NotReady {
    /// Some of it is not on this device.
    NotHere,
    NoPlainText,
    Store(StoreError),
}

impl From<StoreError> for NotReady {
    fn from(err: StoreError) -> Self {
        Self::Store(err)
    }
}

/// What `item` puts on this device's clipboard. Each inner list is one pasteboard item, in the
/// order it was copied. Files copied on another device are the ones fetched from it: their own
/// paths mean nothing here, or name a different file.
pub fn for_clipboard(
    store: &ShelfStore,
    item: &ClipItem,
    plain_only: bool,
) -> Result<Vec<Vec<ClipboardRepresentation>>, NotReady> {
    let mut by_item: BTreeMap<u32, Vec<&RepresentationMeta>> = BTreeMap::new();
    for rep in &item.representations {
        by_item.entry(rep.item_index).or_default().push(rep);
    }
    let read = |rep: &RepresentationMeta| {
        store
            .content(item.id, rep.blob_hash)?
            .ok_or(NotReady::NotHere)
    };
    if plain_only {
        let text = if let Some(text) = text_of_fetched_files(store, item) {
            text?
        } else {
            let texts = by_item
                .values()
                .filter_map(|reps| plain_text_of(reps.iter().copied()));
            let lines = texts
                .map(|rep| Ok(decode_text(&rep.uti, &read(rep)?)))
                .collect::<Result<Vec<String>, NotReady>>()?;
            if lines.is_empty() {
                return Err(NotReady::NoPlainText);
            }
            lines.join("\n")
        };
        return Ok(vec![vec![ClipboardRepresentation {
            uti: PLAIN_TEXT.to_owned(),
            bytes: text.into_bytes(),
        }]]);
    }
    if let Some(paths) = fetched_files(store, item) {
        return Ok(paths?.iter().map(|path| fetched_file(path)).collect());
    }
    let mut items = Vec::with_capacity(by_item.len());
    for reps in by_item.into_values() {
        let out = reps
            .into_iter()
            // Older versions kept the page's address among the formats. No app is given it, and it may
            // never have come here.
            .filter(|rep| rep.uti != SHELF_INTERNAL_UTI && rep.uti != SOURCE_URL_UTI)
            .map(|rep| {
                Ok(ClipboardRepresentation {
                    uti: rep.uti.clone(),
                    bytes: read(rep)?,
                })
            })
            .collect::<Result<Vec<_>, NotReady>>()?;
        if !out.is_empty() {
            items.push(out);
        }
    }
    if items.is_empty() {
        return Err(NotReady::NotHere);
    }
    Ok(items)
}

/// Where the files of a clip from another device are on this one. `None` when the clip has no files
/// or its own paths are right here.
fn fetched_files(store: &ShelfStore, item: &ClipItem) -> Option<Result<Vec<PathBuf>, NotReady>> {
    let ItemDetails::File(meta) = &item.details else {
        return None;
    };
    let here = store.local_file_paths(item);
    let own = meta.entries.iter().map(|entry| Path::new(&entry.path));
    if here.iter().map(PathBuf::as_path).eq(own) {
        return None;
    }
    Some(if store.item_presence(item) == ItemPresence::Here {
        Ok(here)
    } else {
        Err(NotReady::NotHere)
    })
}

/// The plain text of files from another device: where they are on this one. The text that came with
/// them is often their path over there. `None` for any other clip.
pub(crate) fn text_of_fetched_files(
    store: &ShelfStore,
    item: &ClipItem,
) -> Option<Result<String, NotReady>> {
    fetched_files(store, item).map(|paths| Ok(one_per_line(&paths?)))
}

pub(crate) fn one_per_line(paths: &[PathBuf]) -> String {
    let lines: Vec<_> = paths.iter().map(|path| path.to_string_lossy()).collect();
    lines.join("\n")
}

/// One pasteboard item for a file that was fetched from another device.
fn fetched_file(path: &Path) -> Vec<ClipboardRepresentation> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    vec![
        ClipboardRepresentation {
            uti: FILE_URL.to_owned(),
            bytes: file_url(path).into_bytes(),
        },
        ClipboardRepresentation {
            uti: PLAIN_TEXT.to_owned(),
            bytes: name.into_owned().into_bytes(),
        },
    ]
}

fn file_url(path: &Path) -> String {
    let mut url = "file://".to_owned();
    for byte in path.as_os_str().as_encoded_bytes() {
        if byte.is_ascii_alphanumeric() || b"/-_.~".contains(byte) {
            url.push(char::from(*byte));
        } else {
            url.push_str(&format!("%{byte:02X}"));
        }
    }
    url
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use shelf_core::{FakeClock, PrivacyPolicy};
    use shelf_protocol::DeviceId;
    use shelf_store::{IngestOptions, IngestOutcome, StoreConfig, ingest_clipboard_items};

    pub(crate) fn store(dir: &Path) -> ShelfStore {
        ShelfStore::open(&StoreConfig::new(dir.to_owned()), DeviceId::new("mac")).unwrap()
    }

    pub(crate) fn keep(store: &mut ShelfStore, words: &str, clock: &FakeClock) -> ClipItem {
        let copied = [vec![RawRepresentation {
            uti: PLAIN_TEXT.to_owned(),
            bytes: words.as_bytes().to_vec(),
        }]];
        let (privacy, options) = (PrivacyPolicy::default(), IngestOptions::default());
        let mac = DeviceId::new("mac");
        match ingest_clipboard_items(store, &copied, None, &privacy, &mac, clock, &options) {
            Ok(IngestOutcome::Stored { item, .. }) => *item,
            other => panic!("{other:?}"),
        }
    }

    /// Older versions kept the page's address among the formats, and did not always send it.
    #[test]
    fn a_clip_can_be_pasted_without_the_address_an_older_version_kept_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(dir.path());
        let mut item = keep(&mut store, "words", &FakeClock::new(1_766_586_000_000));
        let mut address = item.representations[0].clone();
        address.uti = SOURCE_URL_UTI.to_owned();
        address.blob_hash = shelf_core::hash_bytes(b"never came");
        item.representations.push(address);
        let formats = for_clipboard(&store, &item, false).unwrap().concat();
        assert_eq!(formats.len(), 1);
        assert_eq!(formats[0].bytes, b"words");
    }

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
