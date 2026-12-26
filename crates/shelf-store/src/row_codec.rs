//! SQLite row decoding and fast zero-`serde_json` JSON parsers for `items` rows.

use std::borrow::Cow;
use std::str::FromStr;

use rusqlite::types::ValueRef;
use serde::de::{DeserializeSeed, SeqAccess, Visitor};
use shelf_core::hash_bytes;
use shelf_protocol::{
    ClipItem, CodeLanguage, CodeMeta, ColourMeta, ContentHash, ContentKind, DeviceId, ImageFormat,
    ImageMeta, ItemDetails, ItemId, LinkMeta, RepresentationMeta, SourceAppMeta, TextMeta,
    TokenHint,
};

/// Columns [`row_to_clip_item`] reads, from `items i LEFT JOIN apps a`.
pub(crate) const ITEM_COLUMNS: &str = "i.id, i.created_at_ms, i.updated_at_ms, i.origin_device,
    i.kind, i.details_json, i.title, i.preview_text, i.search_text, i.content_hash,
    i.source_bundle_id, a.name, a.accent_argb, a.icon_hash, i.representations_json, i.is_saved,
    i.is_local_only, i.deleted_at_ms, i.source_url";

/// Columns [`row_to_clip_item`] reads for sync hydration, preserving `base_search_text` so local
/// OCR text cached in `item_ocr` never leaves the device over sync.
const SYNC_ITEM_COLUMNS: &str = "i.id, i.created_at_ms, i.updated_at_ms, i.origin_device,
    i.kind, i.details_json, i.title, i.preview_text, COALESCE(o.base_search_text, i.search_text),
    i.content_hash, i.source_bundle_id, a.name, a.accent_argb, a.icon_hash,
    i.representations_json, i.is_saved, i.is_local_only, i.deleted_at_ms, i.source_url";

/// The start of a statement that reads whole clips with [`row_to_clip_item`].
pub(crate) fn select_items() -> String {
    format!(
        "SELECT {ITEM_COLUMNS} FROM items i LEFT JOIN apps a ON a.bundle_id = i.source_bundle_id"
    )
}

/// The start of a statement that reads whole clips for peer sync, stripping local OCR text via
/// `COALESCE(o.base_search_text, i.search_text)`.
pub(crate) fn select_sync_items() -> String {
    format!(
        "SELECT {SYNC_ITEM_COLUMNS} FROM items i \
         LEFT JOIN apps a ON a.bundle_id = i.source_bundle_id \
         LEFT JOIN item_ocr o ON o.item_seq = i.seq"
    )
}

/// Reads a clip. A row that another version wrote, or that was damaged, is still a clip: whatever
/// cannot be read is left out, and what is left is shown as plain text.
pub(crate) fn row_to_clip_item(row: &rusqlite::Row<'_>) -> rusqlite::Result<ClipItem> {
    Ok(read_row(row)?.0)
}

/// Cursor over a canonical UTF-8 JSON slice for zero-`serde_json` hot-path row decoding.
/// Returns `None` on any whitespace, escape, reordered key, or unexpected token so callers
/// transparently fall back to full `serde_json`.
struct FastJson<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> FastJson<'a> {
    const fn new(s: &'a str) -> Self {
        Self {
            bytes: s.as_bytes(),
            pos: 0,
        }
    }

    fn eat(&mut self, prefix: &[u8]) -> bool {
        if self.bytes[self.pos..].starts_with(prefix) {
            self.pos += prefix.len();
            true
        } else {
            false
        }
    }

    const fn is_eof(&self) -> bool {
        self.pos == self.bytes.len()
    }

    fn parse_u64(&mut self) -> Option<u64> {
        let start = self.pos;
        let mut val = 0u64;
        while let Some(&b) = self.bytes.get(self.pos) {
            if !b.is_ascii_digit() {
                break;
            }
            if self.pos == start
                && b == b'0'
                && self.bytes.get(self.pos + 1).is_some_and(u8::is_ascii_digit)
            {
                return None;
            }
            val = val.checked_mul(10)?.checked_add(u64::from(b - b'0'))?;
            self.pos += 1;
        }
        (self.pos > start).then_some(val)
    }

    fn parse_u32(&mut self) -> Option<u32> {
        u32::try_from(self.parse_u64()?).ok()
    }

    /// Parses a JSON string without escapes (returns `None` on `\` or control bytes so
    /// `serde_json` handles escapes).
    fn parse_plain_str(&mut self) -> Option<&'a str> {
        if !self.eat(b"\"") {
            return None;
        }
        let start = self.pos;
        while let Some(&b) = self.bytes.get(self.pos) {
            if b == b'"' {
                let s = std::str::from_utf8(&self.bytes[start..self.pos]).ok()?;
                self.pos += 1;
                return Some(s);
            }
            if b == b'\\' || b < 0x20 {
                return None;
            }
            self.pos += 1;
        }
        None
    }

    fn parse_hash32(&mut self) -> Option<ContentHash> {
        if !self.eat(b"[") {
            return None;
        }
        let mut out = [0u8; 32];
        for (idx, slot) in out.iter_mut().enumerate() {
            if idx > 0 && !self.eat(b",") {
                return None;
            }
            let n = self.parse_u64()?;
            *slot = u8::try_from(n).ok()?;
        }
        self.eat(b"]").then_some(ContentHash(out))
    }
}

fn parse_text_meta_fast(json: &str) -> Option<TextMeta> {
    let mut j = FastJson::new(json);
    if !j.eat(b"{\"kind\":\"text\",\"char_count\":") {
        return None;
    }
    let char_count = j.parse_u32()?;
    if !j.eat(b",\"word_count\":") {
        return None;
    }
    let word_count = j.parse_u32()?;
    if !j.eat(b",\"line_count\":") {
        return None;
    }
    let line_count = j.parse_u32()?;
    if !j.eat(b",\"token_hint\":") {
        return None;
    }
    let token_hint = if j.eat(b"null") {
        None
    } else {
        Some(match j.parse_plain_str()? {
            "uuid" => TokenHint::Uuid,
            "jwt" => TokenHint::Jwt,
            "email" => TokenHint::Email,
            "ip_address" => TokenHint::IpAddress,
            "unix_timestamp" => TokenHint::UnixTimestamp,
            "git_sha" => TokenHint::GitSha,
            "file_path" => TokenHint::FilePath,
            _ => return None,
        })
    };
    (j.eat(b"}") && j.is_eof()).then_some(TextMeta {
        char_count,
        word_count,
        line_count,
        token_hint,
    })
}

fn parse_code_meta_fast(json: &str) -> Option<CodeMeta> {
    let mut j = FastJson::new(json);
    if !j.eat(b"{\"kind\":\"code\",\"language\":") {
        return None;
    }
    let language = match j.parse_plain_str()? {
        "rust" => CodeLanguage::Rust,
        "type_script" => CodeLanguage::TypeScript,
        "java_script" => CodeLanguage::JavaScript,
        "python" => CodeLanguage::Python,
        "swift" => CodeLanguage::Swift,
        "go" => CodeLanguage::Go,
        "sql" => CodeLanguage::Sql,
        "json" => CodeLanguage::Json,
        "yaml" => CodeLanguage::Yaml,
        "toml" => CodeLanguage::Toml,
        "shell" => CodeLanguage::Shell,
        "diff" => CodeLanguage::Diff,
        "html" => CodeLanguage::Html,
        "css" => CodeLanguage::Css,
        "markdown" => CodeLanguage::Markdown,
        "stack_trace" => CodeLanguage::StackTrace,
        "generic" => CodeLanguage::Generic,
        _ => return None,
    };
    if !j.eat(b",\"line_count\":") {
        return None;
    }
    let line_count = j.parse_u32()?;
    if !j.eat(b",\"char_count\":") {
        return None;
    }
    let char_count = j.parse_u32()?;
    (j.eat(b"}") && j.is_eof()).then_some(CodeMeta {
        language,
        line_count,
        char_count,
    })
}

fn parse_image_meta_fast(json: &str) -> Option<ImageMeta> {
    let mut j = FastJson::new(json);
    if !j.eat(b"{\"kind\":\"image\",\"width\":") {
        return None;
    }
    let width = j.parse_u32()?;
    if !j.eat(b",\"height\":") {
        return None;
    }
    let height = j.parse_u32()?;
    if !j.eat(b",\"format\":") {
        return None;
    }
    let format = match j.parse_plain_str()? {
        "png" => ImageFormat::Png,
        "jpeg" => ImageFormat::Jpeg,
        "webp" => ImageFormat::Webp,
        "tiff" => ImageFormat::Tiff,
        "heic" => ImageFormat::Heic,
        "gif" => ImageFormat::Gif,
        "bmp" => ImageFormat::Bmp,
        "svg" => ImageFormat::Svg,
        "unknown" => ImageFormat::Unknown,
        _ => return None,
    };
    if !j.eat(b",\"byte_size\":") {
        return None;
    }
    let byte_size = j.parse_u64()?;
    if !j.eat(b",\"thumb_hash\":") {
        return None;
    }
    let thumb_hash = if j.eat(b"null") {
        None
    } else {
        Some(j.parse_hash32()?)
    };
    (j.eat(b"}") && j.is_eof()).then_some(ImageMeta {
        width,
        height,
        format,
        byte_size,
        thumb_hash,
    })
}

fn parse_link_meta_fast(json: &str) -> Option<LinkMeta> {
    let mut j = FastJson::new(json);
    if !j.eat(b"{\"kind\":\"link\",\"url\":") {
        return None;
    }
    let url = j.parse_plain_str()?;
    if !j.eat(b",\"scheme\":") {
        return None;
    }
    let scheme = j.parse_plain_str()?;
    if !j.eat(b",\"host\":") {
        return None;
    }
    let host = j.parse_plain_str()?;
    if !j.eat(b",\"path_preview\":") {
        return None;
    }
    let path_preview = j.parse_plain_str()?;
    if !j.eat(b",\"title\":") {
        return None;
    }
    let title = if j.eat(b"null") {
        None
    } else {
        Some(j.parse_plain_str()?.to_owned())
    };
    (j.eat(b"}") && j.is_eof()).then(|| LinkMeta {
        url: url.to_owned(),
        scheme: scheme.to_owned(),
        host: host.to_owned(),
        path_preview: path_preview.to_owned(),
        title,
    })
}

fn parse_colour_meta_fast(json: &str) -> Option<ColourMeta> {
    let mut j = FastJson::new(json);
    if !j.eat(b"{\"kind\":\"colour\",\"r\":") {
        return None;
    }
    let r = u8::try_from(j.parse_u64()?).ok()?;
    if !j.eat(b",\"g\":") {
        return None;
    }
    let g = u8::try_from(j.parse_u64()?).ok()?;
    if !j.eat(b",\"b\":") {
        return None;
    }
    let b = u8::try_from(j.parse_u64()?).ok()?;
    if !j.eat(b",\"a\":") {
        return None;
    }
    let a = u8::try_from(j.parse_u64()?).ok()?;
    if !j.eat(b",\"original\":") {
        return None;
    }
    let original = j.parse_plain_str()?;
    (j.eat(b"}") && j.is_eof()).then(|| ColourMeta {
        r,
        g,
        b,
        a,
        original: original.to_owned(),
    })
}

/// Deserialises [`ItemDetails`] via fast zero-`serde_json` parsers for canonical variants,
/// falling back directly to full [`serde_json::from_str::<ItemDetails>`] whenever keys are
/// reordered, escaped, duplicated, or non-canonical so tagged-enum validation is never bypassed.
fn parse_item_details(json: &str) -> Option<ItemDetails> {
    if let Some(rest) = json.strip_prefix("{\"kind\":\"") {
        if rest.starts_with("text\",")
            && let Some(meta) = parse_text_meta_fast(json)
        {
            return Some(ItemDetails::Text(meta));
        }
        if rest.starts_with("code\",")
            && let Some(meta) = parse_code_meta_fast(json)
        {
            return Some(ItemDetails::Code(meta));
        }
        if rest.starts_with("link\",")
            && let Some(meta) = parse_link_meta_fast(json)
        {
            return Some(ItemDetails::Link(meta));
        }
        if rest.starts_with("image\",")
            && let Some(meta) = parse_image_meta_fast(json)
        {
            return Some(ItemDetails::Image(meta));
        }
        if rest.starts_with("colour\",")
            && let Some(meta) = parse_colour_meta_fast(json)
        {
            return Some(ItemDetails::Colour(meta));
        }
    }
    serde_json::from_str::<ItemDetails>(json).ok()
}

fn parse_representations_fast(json: &str, estimated: usize) -> Option<Vec<RepresentationMeta>> {
    let mut j = FastJson::new(json);
    if !j.eat(b"[") {
        return None;
    }
    if j.eat(b"]") {
        return j.is_eof().then(Vec::new);
    }
    let mut out = Vec::with_capacity(estimated);
    loop {
        if !j.eat(b"{\"uti\":") {
            return None;
        }
        let uti = j.parse_plain_str()?;
        if !j.eat(b",\"mime\":") {
            return None;
        }
        let mime = j.parse_plain_str()?;
        if !j.eat(b",\"blob_hash\":") {
            return None;
        }
        let blob_hash = j.parse_hash32()?;
        if !j.eat(b",\"byte_size\":") {
            return None;
        }
        let byte_size = j.parse_u64()?;
        let item_index = if j.eat(b",\"item_index\":") {
            j.parse_u32()?
        } else {
            0
        };
        if !j.eat(b"}") {
            return None;
        }
        out.push(RepresentationMeta {
            uti: uti.to_owned(),
            mime: mime.to_owned(),
            blob_hash,
            byte_size,
            item_index,
        });
        if j.eat(b",") {
            continue;
        }
        if j.eat(b"]") {
            return j.is_eof().then_some(out);
        }
        return None;
    }
}

/// Deserialises `representations_json` via a fast zero-`serde_json` byte scanner with exact
/// `Vec` capacity, falling back to an exact-capacity `serde_json` visitor for escapes/whitespace.
fn parse_representations(json: &str) -> Option<Vec<RepresentationMeta>> {
    if json == "[]" {
        return Some(Vec::new());
    }
    let estimated = json
        .as_bytes()
        .iter()
        .filter(|&&b| b == b'{')
        .count()
        .min(32);
    if let Some(reps) = parse_representations_fast(json, estimated) {
        return Some(reps);
    }
    struct RepVecSeed(usize);
    impl<'de> DeserializeSeed<'de> for RepVecSeed {
        type Value = Vec<RepresentationMeta>;

        fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            struct RepVecVisitor(usize);
            impl<'de> Visitor<'de> for RepVecVisitor {
                type Value = Vec<RepresentationMeta>;

                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("a sequence of RepresentationMeta")
                }

                fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
                where
                    A: SeqAccess<'de>,
                {
                    let mut out = Vec::with_capacity(self.0);
                    while let Some(item) = seq.next_element()? {
                        out.push(item);
                    }
                    Ok(out)
                }
            }
            deserializer.deserialize_seq(RepVecVisitor(self.0))
        }
    }
    let mut de = serde_json::Deserializer::from_str(json);
    let reps = RepVecSeed(estimated).deserialize(&mut de).ok()?;
    de.end().ok()?;
    Some(reps)
}

/// [`row_to_clip_item`], and whether all of the clip could be read.
pub(crate) fn read_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<(ClipItem, bool)> {
    let time = |i| -> rusqlite::Result<u64> {
        Ok(u64::try_from(row.get_ref(i)?.as_i64().unwrap_or(0)).unwrap_or(0))
    };
    let optional = |i| -> rusqlite::Result<Option<String>> {
        Ok(match row.get_ref(i)? {
            ValueRef::Null => None,
            _ => Some(lossy_text(row, i)?),
        })
    };
    let id = borrowed_text(row, 0)?;
    let content_hash = borrowed_text(row, 9)?;
    let search_text = lossy_text(row, 8)?;
    let details_json = borrowed_text(row, 5)?;
    let details: Option<ItemDetails> = parse_item_details(&details_json);
    let kind_str = borrowed_text(row, 4)?;
    let kind = ContentKind::from_str(&kind_str).ok();
    let hash = ContentHash::from_str(&content_hash).ok();
    let representations_json = borrowed_text(row, 14)?;
    let representations: Option<Vec<RepresentationMeta>> =
        parse_representations(&representations_json);
    let whole = kind.is_some() && details.is_some() && hash.is_some() && representations.is_some();
    let (kind, details) = match (kind, details) {
        (Some(kind), Some(details)) => (kind, details),
        (None, Some(details)) => (details.kind(), details),
        (_, None) => (
            ContentKind::Text,
            ItemDetails::Text(plain_meta(&search_text)),
        ),
    };
    let representations = representations.unwrap_or_else(|| {
        let each: Vec<serde_json::Value> =
            serde_json::from_str(&representations_json).unwrap_or_default();
        each.into_iter()
            .filter_map(|rep| serde_json::from_value(rep).ok())
            .collect()
    });
    let app_name = optional(11)?;

    let item = ClipItem {
        // Digests stand in for an ID or hash that cannot be read, so that two such clips differ.
        id: item_id_or_digest(&id),
        created_at_ms: time(1)?,
        updated_at_ms: time(2)?,
        origin_device: DeviceId::new(lossy_text(row, 3)?),
        kind,
        details,
        title: optional(6)?,
        preview_text: lossy_text(row, 7)?,
        search_text,
        content_hash: hash.unwrap_or_else(|| hash_bytes(content_hash.as_bytes())),
        source_app: optional(10)?.map(|bundle_id| SourceAppMeta {
            name: app_name.unwrap_or_else(|| bundle_id.clone()),
            bundle_id,
            accent_argb: row
                .get_ref(12)
                .ok()
                .and_then(|v| u32::try_from(v.as_i64().ok()?).ok()),
            icon_hash: match row.get_ref(13) {
                Ok(ValueRef::Null) | Err(_) => None,
                Ok(_) => borrowed_text(row, 13)
                    .ok()
                    .and_then(|hash| ContentHash::from_str(&hash).ok()),
            },
        }),
        source_url: optional(18)?,
        representations,
        is_saved: time(15)? != 0,
        is_local_only: time(16)? != 0,
        deleted_at_ms: match row.get_ref(17)? {
            ValueRef::Null => None,
            _ => Some(time(17)?),
        },
    };
    Ok((item, whole))
}

fn borrowed_text<'a>(row: &'a rusqlite::Row<'_>, column: usize) -> rusqlite::Result<Cow<'a, str>> {
    Ok(match row.get_ref(column)? {
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => String::from_utf8_lossy(bytes),
        ValueRef::Integer(number) => Cow::Owned(number.to_string()),
        ValueRef::Real(number) => Cow::Owned(number.to_string()),
        ValueRef::Null => Cow::Borrowed(""),
    })
}

/// The ID in `text`, or one made from it when it is not an ID.
pub(crate) fn item_id_or_digest(text: &str) -> ItemId {
    text.parse().unwrap_or_else(|_| {
        let mut bytes = [0; 16];
        bytes.copy_from_slice(&hash_bytes(text.as_bytes()).0[..16]);
        ItemId(bytes)
    })
}

/// Reads any column as text, whatever is in it.
pub(crate) fn lossy_text(row: &rusqlite::Row<'_>, column: usize) -> rusqlite::Result<String> {
    Ok(match row.get_ref(column)? {
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
            String::from_utf8_lossy(bytes).into_owned()
        }
        ValueRef::Integer(number) => number.to_string(),
        ValueRef::Real(number) => number.to_string(),
        ValueRef::Null => String::new(),
    })
}

fn plain_meta(text: &str) -> TextMeta {
    let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
    TextMeta {
        char_count: count(text.chars().count()),
        word_count: count(text.split_whitespace().count()),
        line_count: count(text.lines().count()),
        token_hint: None,
    }
}

pub(crate) const fn lang_of(details: &ItemDetails) -> Option<&'static str> {
    match details {
        ItemDetails::Code(meta) => Some(meta.language.as_str()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_json_parsers_match_serde_json_across_canonical_escaped_and_reordered_inputs() {
        let hash = hash_bytes(b"payload");
        let samples = vec![
            ItemDetails::Text(TextMeta {
                char_count: 123,
                word_count: 19,
                line_count: 4,
                token_hint: None,
            }),
            ItemDetails::Text(TextMeta {
                char_count: 36,
                word_count: 1,
                line_count: 1,
                token_hint: Some(TokenHint::Uuid),
            }),
            ItemDetails::Code(CodeMeta {
                language: CodeLanguage::TypeScript,
                line_count: 42,
                char_count: 900,
            }),
            ItemDetails::Code(CodeMeta {
                language: CodeLanguage::StackTrace,
                line_count: 12,
                char_count: 310,
            }),
            ItemDetails::Link(LinkMeta {
                url: "https://example.com/a?b=1&c=2".into(),
                scheme: "https".into(),
                host: "example.com".into(),
                path_preview: "/a?b=1&c=2".into(),
                title: Some("Example Page".into()),
            }),
            ItemDetails::Link(LinkMeta {
                url: "https://example.com/\"quoted\"\\path".into(),
                scheme: "https".into(),
                host: "example.com".into(),
                path_preview: "/\"quoted\"".into(),
                title: None,
            }),
            ItemDetails::Image(ImageMeta {
                width: 3456,
                height: 2234,
                format: ImageFormat::Png,
                byte_size: 420_000,
                thumb_hash: Some(hash),
            }),
            ItemDetails::Image(ImageMeta {
                width: 64,
                height: 64,
                format: ImageFormat::Webp,
                byte_size: 812,
                thumb_hash: None,
            }),
            ItemDetails::Colour(ColourMeta {
                r: 255,
                g: 128,
                b: 0,
                a: 255,
                original: "#FF8000".into(),
            }),
        ];
        for details in samples {
            let json = serde_json::to_string(&details).unwrap();
            assert_eq!(parse_item_details(&json), Some(details.clone()), "{json}");
            let pretty = serde_json::to_string_pretty(&details).unwrap();
            assert_eq!(parse_item_details(&pretty), Some(details), "{pretty}");
        }
        // Reordered keys fall back cleanly.
        let reordered =
            r#"{"char_count":5,"kind":"text","line_count":1,"token_hint":null,"word_count":1}"#;
        assert_eq!(
            parse_item_details(reordered),
            serde_json::from_str::<ItemDetails>(reordered).ok()
        );
        // Duplicate `kind` tag and malformed unknown fields must reject just like `ItemDetails`.
        for invalid in [
            r#"{"kind":"text","char_count":1,"word_count":1,"line_count":1,"token_hint":null,"kind":"image"}"#,
            r#"{"kind":"text","char_count":1,"word_count":1,"line_count":1,"token_hint":null,"bad":1e400}"#,
            r#"{"kind":"text","char_count":1,"word_count":1,"line_count":1,"token_hint":null,"bad":"\ud800"}"#,
            "{bad",
        ] {
            assert_eq!(
                parse_item_details(invalid),
                serde_json::from_str::<ItemDetails>(invalid).ok(),
                "{invalid}"
            );
            assert_eq!(parse_item_details(invalid), None, "{invalid}");
        }

        // Representations: empty, single, multi, escaped, legacy without item_index, and malformed.
        assert_eq!(parse_representations("[]"), Some(Vec::new()));
        let reps = vec![
            RepresentationMeta {
                uti: "public.utf8-plain-text".into(),
                mime: "text/plain".into(),
                blob_hash: hash,
                byte_size: 42,
                item_index: 0,
            },
            RepresentationMeta {
                uti: "public.html".into(),
                mime: "text/html".into(),
                blob_hash: hash_bytes(b"html"),
                byte_size: 99,
                item_index: 1,
            },
        ];
        let reps_json = serde_json::to_string(&reps).unwrap();
        let parsed = parse_representations(&reps_json).unwrap();
        assert_eq!(parsed, reps);
        assert_eq!(parsed.capacity(), 2);

        let pretty_reps = serde_json::to_string_pretty(&reps).unwrap();
        assert_eq!(parse_representations(&pretty_reps), Some(reps));

        let legacy_no_index = reps_json.replace(",\"item_index\":0", "");
        assert_eq!(
            parse_representations(&legacy_no_index),
            serde_json::from_str::<Vec<RepresentationMeta>>(&legacy_no_index).ok()
        );
        assert_eq!(parse_representations("[{\"uti\":\"bad\""), None);
    }
}
