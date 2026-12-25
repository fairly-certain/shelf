//! Lossless Core Data blob unwrapping and Paste payload/preview decoding across all observed
//! formats (`LZFSE+bplist`, `bplist`, `raw_deflate+json`, `json`).

use std::collections::BTreeMap;
use std::fs;
use std::io::{Cursor, Read};
use std::path::Path;

use base64::Engine;
use flate2::read::DeflateDecoder;
use serde::Deserialize;

use crate::MigrateError;

/// Core Data prefix byte indicating an inline BLOB payload.
const CORE_DATA_INLINE: u8 = 0x01;
/// Core Data prefix byte indicating an external file UUID inside `.db_SUPPORT/_EXTERNAL_DATA/`.
const CORE_DATA_EXTERNAL: u8 = 0x02;

/// Observed wire encoding for `ZITEMDATAENTITY.ZRAWPASTEBOARDITEMS`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PayloadEncoding {
    LzfseBplist,
    LzfseJson,
    Bplist,
    Json,
    RawDeflateJson,
    RawDeflateBplist,
}

impl PayloadEncoding {
    /// Canonical reporting label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LzfseBplist => "lzfse+bplist",
            Self::LzfseJson => "lzfse+json",
            Self::Bplist => "bplist",
            Self::Json => "json",
            Self::RawDeflateJson => "raw_deflate+json",
            Self::RawDeflateBplist => "raw_deflate+bplist",
        }
    }
}

/// Single decoded macOS pasteboard item preserving Paste's canonical `types` order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedPasteboardItem {
    /// Canonical UTI order recorded by Paste.
    pub types: Vec<String>,
    /// Decoded raw byte payload per UTI.
    pub data_by_type: BTreeMap<String, Vec<u8>>,
}

/// Lightweight structured metadata extracted from `ZITEMENTITY.ZRAWPREVIEW` (without keeping
/// Paste's 936 MB of redundant link preview screenshots).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DecodedPreview {
    pub kind: Option<String>,
    pub url: Option<String>,
    pub url_name: Option<String>,
    pub colour_code: Option<u32>,
    pub file_paths: Vec<String>,
    pub files_total_size: Option<u64>,
    pub text_fallback: Option<String>,
    pub image_fallback: Option<Vec<u8>>,
}

/// Unwraps a Core Data external-storage BLOB (`0x01` inline or `0x02` UUID external file).
pub fn unwrap_core_data_blob<'a>(
    raw: &'a [u8],
    external_dir: &Path,
) -> Result<std::borrow::Cow<'a, [u8]>, MigrateError> {
    if raw.is_empty() {
        return Ok(std::borrow::Cow::Borrowed(raw));
    }
    match raw[0] {
        CORE_DATA_INLINE => Ok(std::borrow::Cow::Borrowed(&raw[1..])),
        CORE_DATA_EXTERNAL if raw.len() < 100 => {
            let uuid_bytes = raw[1..].strip_suffix(&[0]).unwrap_or_else(|| &raw[1..]);
            let uuid = std::str::from_utf8(uuid_bytes)
                .map_err(|e| MigrateError::Decode(format!("invalid external UUID: {e}")))?
                .trim();
            let path = external_dir.join(uuid);
            let bytes = fs::read(&path).map_err(|e| {
                MigrateError::Decode(format!("missing external blob {}: {e}", path.display()))
            })?;
            Ok(std::borrow::Cow::Owned(bytes))
        }
        _ => Ok(std::borrow::Cow::Borrowed(raw)),
    }
}

/// Decodes a `ZITEMDATAENTITY.ZRAWPASTEBOARDITEMS` payload after Core Data unwrapping.
///
/// Always checks Apple LZFSE magic (`bvx1`/`bvx2`/`bvxn`/`bvx-`), `bplist00`, and JSON markers
/// **before** falling back to raw RFC 1951 deflate so LZFSE streams cannot false-positive as short
/// deflate streams.
pub fn decode_pasteboard_items(
    payload: &[u8],
) -> Result<(Vec<DecodedPasteboardItem>, PayloadEncoding), MigrateError> {
    if payload.is_empty() {
        return Err(MigrateError::Decode("empty pasteboard payload".into()));
    }

    if is_lzfse_magic(payload) {
        let mut decompressed = Vec::with_capacity(payload.len().saturating_mul(4));
        lzfse_rust::decode_bytes(payload, &mut decompressed)
            .map_err(|e| MigrateError::Decode(format!("lzfse decode failed: {e}")))?;
        if decompressed.starts_with(b"bplist00") {
            let items = parse_bplist_items(&decompressed)?;
            return Ok((items, PayloadEncoding::LzfseBplist));
        }
        if matches!(decompressed.first(), Some(b'[' | b'{')) {
            let items = parse_json_items(&decompressed)?;
            return Ok((items, PayloadEncoding::LzfseJson));
        }
        return Err(MigrateError::Decode(
            "unexpected payload inside LZFSE stream".into(),
        ));
    }

    if payload.starts_with(b"bplist00") {
        let items = parse_bplist_items(payload)?;
        return Ok((items, PayloadEncoding::Bplist));
    }

    if matches!(payload.first(), Some(b'[' | b'{')) {
        let items = parse_json_items(payload)?;
        return Ok((items, PayloadEncoding::Json));
    }

    let mut decompressed = Vec::with_capacity(payload.len().saturating_mul(3));
    let mut decoder = DeflateDecoder::new(payload);
    decoder
        .read_to_end(&mut decompressed)
        .map_err(|e| MigrateError::Decode(format!("raw deflate decode failed: {e}")))?;

    if decompressed.starts_with(b"bplist00") {
        let items = parse_bplist_items(&decompressed)?;
        Ok((items, PayloadEncoding::RawDeflateBplist))
    } else if matches!(decompressed.first(), Some(b'[' | b'{')) {
        let items = parse_json_items(&decompressed)?;
        Ok((items, PayloadEncoding::RawDeflateJson))
    } else {
        Err(MigrateError::Decode(
            "deflated payload was neither JSON nor binary plist".into(),
        ))
    }
}

/// Decodes a `ZITEMENTITY.ZRAWPREVIEW` blob (uncompressed JSON or binary plist) to extract link
/// titles, file paths, colour codes, and text/image fallbacks.
pub fn decode_preview(payload: &[u8]) -> Result<Option<DecodedPreview>, MigrateError> {
    if payload.is_empty() {
        return Ok(None);
    }
    if payload.starts_with(b"bplist00") {
        let value = plist::Value::from_reader(Cursor::new(payload))
            .map_err(|e| MigrateError::Decode(format!("preview bplist parse failed: {e}")))?;
        return Ok(Some(extract_preview_from_plist(&value)));
    }
    if matches!(payload.first(), Some(b'{')) {
        let value: serde_json::Value = serde_json::from_slice(payload)
            .map_err(|e| MigrateError::Decode(format!("preview json parse failed: {e}")))?;
        return Ok(Some(extract_preview_from_json(&value)));
    }
    Ok(None)
}

fn is_lzfse_magic(bytes: &[u8]) -> bool {
    bytes.len() >= 4 && matches!(&bytes[..4], b"bvx1" | b"bvx2" | b"bvxn" | b"bvx-")
}

#[derive(Deserialize)]
struct RawJsonPasteboardItem {
    #[serde(default)]
    types: Vec<String>,
    #[serde(default, rename = "dataByType")]
    data_by_type: BTreeMap<String, String>,
}

fn parse_json_items(bytes: &[u8]) -> Result<Vec<DecodedPasteboardItem>, MigrateError> {
    let raw_items: Vec<RawJsonPasteboardItem> = serde_json::from_slice(bytes)
        .map_err(|e| MigrateError::Decode(format!("json pasteboard items parse failed: {e}")))?;
    let mut out = Vec::with_capacity(raw_items.len());
    for raw in raw_items {
        let mut data_by_type = BTreeMap::new();
        for (uti, b64) in raw.data_by_type {
            let decoded = if b64.is_empty() {
                Vec::new()
            } else {
                base64::engine::general_purpose::STANDARD
                    .decode(b64.as_bytes())
                    .map_err(|e| {
                        MigrateError::Decode(format!("invalid base64 for UTI {uti}: {e}"))
                    })?
            };
            data_by_type.insert(uti, decoded);
        }
        let types = if raw.types.is_empty() {
            data_by_type.keys().cloned().collect()
        } else {
            raw.types
        };
        out.push(DecodedPasteboardItem {
            types,
            data_by_type,
        });
    }
    Ok(out)
}

fn parse_bplist_items(bytes: &[u8]) -> Result<Vec<DecodedPasteboardItem>, MigrateError> {
    let root = plist::Value::from_reader(Cursor::new(bytes))
        .map_err(|e| MigrateError::Decode(format!("bplist parse failed: {e}")))?;
    let array = root
        .as_array()
        .ok_or_else(|| MigrateError::Decode("bplist root is not an array".into()))?;
    let mut out = Vec::with_capacity(array.len());
    for elem in array {
        let dict = elem
            .as_dictionary()
            .ok_or_else(|| MigrateError::Decode("bplist item element is not a dict".into()))?;
        let mut data_by_type = BTreeMap::new();
        if let Some(map) = dict.get("dataByType").and_then(plist::Value::as_dictionary) {
            for (uti, val) in map {
                let bytes = match val {
                    plist::Value::Data(d) => d.clone(),
                    plist::Value::String(s) => s.as_bytes().to_vec(),
                    plist::Value::Array(_) if uti == "NSFilenamesPboardType" => {
                        let mut buf = Vec::new();
                        if val.to_writer_binary(&mut buf).is_ok() {
                            buf
                        } else {
                            Vec::new()
                        }
                    }
                    _ => Vec::new(),
                };
                data_by_type.insert(uti.clone(), bytes);
            }
        }
        let types: Vec<String> = dict
            .get("types")
            .and_then(plist::Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_string().map(ToOwned::to_owned))
                    .collect()
            })
            .unwrap_or_else(|| data_by_type.keys().cloned().collect());
        out.push(DecodedPasteboardItem {
            types,
            data_by_type,
        });
    }
    Ok(out)
}

fn extract_preview_from_json(v: &serde_json::Value) -> DecodedPreview {
    let mut out = DecodedPreview::default();
    let Some(obj) = v.as_object() else {
        return out;
    };
    out.kind = obj
        .get("type")
        .and_then(serde_json::Value::as_str)
        .map(ToOwned::to_owned);
    out.url = obj.get("url").and_then(|u| match u {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Object(m) => m
            .get("relative")
            .and_then(serde_json::Value::as_str)
            .map(ToOwned::to_owned),
        _ => None,
    });
    out.url_name = obj
        .get("urlName")
        .and_then(serde_json::Value::as_str)
        .map(ToOwned::to_owned);
    out.colour_code = obj
        .get("colorCode")
        .and_then(serde_json::Value::as_u64)
        .and_then(|n| u32::try_from(n).ok());
    out.files_total_size = obj
        .get("filesTotalSize")
        .and_then(serde_json::Value::as_u64);
    if let Some(paths) = obj.get("filePaths").and_then(serde_json::Value::as_array) {
        out.file_paths = paths
            .iter()
            .filter_map(|p| p.as_str().map(ToOwned::to_owned))
            .collect();
    }
    if let Some(t) = obj.get("text") {
        out.text_fallback = extract_json_attributed_text(t);
    }
    if let Some(b64) = obj.get("imageData").and_then(serde_json::Value::as_str)
        && !b64.is_empty()
        && let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64.as_bytes())
    {
        out.image_fallback = Some(bytes);
    }
    out
}

fn extract_json_attributed_text(v: &serde_json::Value) -> Option<String> {
    match v {
        serde_json::Value::String(s) if !s.is_empty() => Some(s.clone()),
        serde_json::Value::Array(arr) => {
            let mut combined = String::new();
            for item in arr {
                if let Some(s) = item.as_str() {
                    combined.push_str(s);
                }
            }
            if combined.is_empty() {
                None
            } else {
                Some(combined)
            }
        }
        serde_json::Value::Object(map) => map.get("runs").and_then(extract_json_attributed_text),
        _ => None,
    }
}

fn extract_preview_from_plist(v: &plist::Value) -> DecodedPreview {
    let mut out = DecodedPreview::default();
    let Some(dict) = v.as_dictionary() else {
        return out;
    };
    out.kind = dict
        .get("type")
        .and_then(plist::Value::as_string)
        .map(ToOwned::to_owned);
    out.url = dict.get("url").and_then(|u| match u {
        plist::Value::String(s) => Some(s.clone()),
        plist::Value::Dictionary(m) => m
            .get("relative")
            .and_then(plist::Value::as_string)
            .map(ToOwned::to_owned),
        _ => None,
    });
    out.url_name = dict
        .get("urlName")
        .and_then(plist::Value::as_string)
        .map(ToOwned::to_owned);
    out.colour_code = dict
        .get("colorCode")
        .and_then(plist::Value::as_unsigned_integer)
        .and_then(|n| u32::try_from(n).ok());
    out.files_total_size = dict
        .get("filesTotalSize")
        .and_then(plist::Value::as_unsigned_integer);
    if let Some(paths) = dict.get("filePaths").and_then(plist::Value::as_array) {
        out.file_paths = paths
            .iter()
            .filter_map(|p| p.as_string().map(ToOwned::to_owned))
            .collect();
    }
    if let Some(t) = dict.get("text") {
        out.text_fallback = extract_plist_attributed_text(t);
    }
    if let Some(bytes) = dict.get("imageData").and_then(plist::Value::as_data)
        && !bytes.is_empty()
    {
        out.image_fallback = Some(bytes.to_vec());
    }
    out
}

fn extract_plist_attributed_text(v: &plist::Value) -> Option<String> {
    match v {
        plist::Value::String(s) if !s.is_empty() => Some(s.clone()),
        plist::Value::Array(arr) => {
            let mut combined = String::new();
            for item in arr {
                if let Some(s) = item.as_string() {
                    combined.push_str(s);
                }
            }
            if combined.is_empty() {
                None
            } else {
                Some(combined)
            }
        }
        plist::Value::Dictionary(map) => map.get("runs").and_then(extract_plist_attributed_text),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::DeflateEncoder;
    use std::io::Write;

    #[test]
    fn decodes_raw_deflate_json_pasteboard_items() {
        let json = br#"[{"types":["public.utf8-plain-text"],"dataByType":{"public.utf8-plain-text":"aGVsbG8="}}]"#;
        let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
        enc.write_all(json).unwrap();
        let compressed = enc.finish().unwrap();

        let (items, encoding) = decode_pasteboard_items(&compressed).unwrap();
        assert_eq!(encoding, PayloadEncoding::RawDeflateJson);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].types, vec!["public.utf8-plain-text"]);
        assert_eq!(
            items[0].data_by_type.get("public.utf8-plain-text").unwrap(),
            b"hello"
        );
    }

    #[test]
    fn decodes_lzfse_bplist_pasteboard_items() {
        let mut data_by_type = plist::Dictionary::new();
        data_by_type.insert(
            "public.utf8-plain-text".into(),
            plist::Value::Data(b"hello lzfse".to_vec()),
        );
        let mut elem = plist::Dictionary::new();
        elem.insert(
            "types".into(),
            plist::Value::Array(vec![plist::Value::String("public.utf8-plain-text".into())]),
        );
        elem.insert("dataByType".into(), plist::Value::Dictionary(data_by_type));
        let root = plist::Value::Array(vec![plist::Value::Dictionary(elem)]);

        let mut bplist_bytes = Vec::new();
        root.to_writer_binary(&mut bplist_bytes).unwrap();
        let mut lzfse_bytes = Vec::new();
        lzfse_rust::encode_bytes(&bplist_bytes, &mut lzfse_bytes).unwrap();

        let (items, encoding) = decode_pasteboard_items(&lzfse_bytes).unwrap();
        assert_eq!(encoding, PayloadEncoding::LzfseBplist);
        assert_eq!(items.len(), 1);
        assert_eq!(
            items[0].data_by_type.get("public.utf8-plain-text").unwrap(),
            b"hello lzfse"
        );
    }

    #[test]
    fn decodes_swift_relative_url_and_attributed_text_previews() {
        let mut url_dict = plist::Dictionary::new();
        url_dict.insert(
            "relative".into(),
            plist::Value::String("https://fairlycertain.dev".into()),
        );
        let mut root = plist::Dictionary::new();
        root.insert("type".into(), plist::Value::String("link".into()));
        root.insert("url".into(), plist::Value::Dictionary(url_dict));
        root.insert(
            "urlName".into(),
            plist::Value::String("Fairly Certain".into()),
        );
        let mut buf = Vec::new();
        plist::Value::Dictionary(root)
            .to_writer_binary(&mut buf)
            .unwrap();

        let prev = decode_preview(&buf).unwrap().unwrap();
        assert_eq!(prev.url.as_deref(), Some("https://fairlycertain.dev"));
        assert_eq!(prev.url_name.as_deref(), Some("Fairly Certain"));
    }

    #[test]
    fn preserves_inline_ns_filenames_array_in_bplist_item() {
        let mut data_by_type = plist::Dictionary::new();
        data_by_type.insert(
            "NSFilenamesPboardType".into(),
            plist::Value::Array(vec![
                plist::Value::String("/tmp/one.txt".into()),
                plist::Value::String("/tmp/two.txt".into()),
            ]),
        );
        let mut elem = plist::Dictionary::new();
        elem.insert(
            "types".into(),
            plist::Value::Array(vec![plist::Value::String("NSFilenamesPboardType".into())]),
        );
        elem.insert("dataByType".into(), plist::Value::Dictionary(data_by_type));
        let root = plist::Value::Array(vec![plist::Value::Dictionary(elem)]);

        let mut bplist_bytes = Vec::new();
        root.to_writer_binary(&mut bplist_bytes).unwrap();

        let (items, encoding) = decode_pasteboard_items(&bplist_bytes).unwrap();
        assert_eq!(encoding, PayloadEncoding::Bplist);
        let raw = items[0].data_by_type.get("NSFilenamesPboardType").unwrap();
        assert_eq!(
            crate::uti::decode_filenames_plist(raw),
            vec!["/tmp/one.txt", "/tmp/two.txt"]
        );
    }
}
