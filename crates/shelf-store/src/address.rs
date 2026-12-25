//! The address of the page a clip was copied from, as the browser put it on the clipboard.
//!
//! | Browser | macOS | Linux |
//! |---|---|---|
//! | Chromium and apps built on it | [`SOURCE_URL_UTI`] | `chromium/x-source-url` |
//! | Firefox | nothing | `text/x-moz-url-priv`, the site without the page |
//! | Safari | inside the web archive it adds to a selection | - |
//!
//! `shelf-platform` hands over both Linux types as [`SOURCE_URL_UTI`].

use std::borrow::Cow;

use rusqlite::{Transaction, params};
use shelf_core::page::MAX_ADDRESS_BYTES;
use shelf_core::{Page, hash_bytes};
use shelf_protocol::{ClipItem, ContentHash, RepresentationMeta};

use crate::StoreError;
use crate::ingest::RawRepresentation;
use crate::site_icons::forget_site;

/// UTI under which Chromium browsers record the page a clip was copied from.
pub const SOURCE_URL_UTI: &str = "org.chromium.source-url";
const WEB_ARCHIVE_UTI: &str = "com.apple.webarchive";

/// The page a copy says it was made on.
#[must_use]
pub fn copied_from(items: &[Vec<RawRepresentation>]) -> Option<String> {
    let formats = items.iter().flatten();
    page_address(
        formats.map(|rep| (rep.uti.as_str(), rep.bytes.as_slice())),
        |bytes| Some(bytes.into()),
    )
}

/// The formats a clip is made of. Older versions kept the address among them, where it says nothing
/// about what was copied.
pub(crate) fn content(
    formats: &[RepresentationMeta],
) -> impl Iterator<Item = &RepresentationMeta> + Clone {
    formats.iter().filter(|rep| rep.uti != SOURCE_URL_UTI)
}

/// Metadata representations excluded from payload identity comparisons.
pub(crate) fn is_metadata_uti(uti: &str) -> bool {
    uti == SOURCE_URL_UTI
        || uti == shelf_protocol::formats::PASTEBOARD_SOURCE_UTI
        || shelf_protocol::formats::is_internal_format(uti)
}

/// Content representations (excluding page URL, pasteboard source marker, and internal marker).
pub(crate) fn payload_reps(
    formats: &[RepresentationMeta],
) -> impl Iterator<Item = &RepresentationMeta> + Clone {
    formats.iter().filter(|rep| !is_metadata_uti(&rep.uti))
}

/// Whether two clips are made of the same payload bytes, independent of arrival order or
/// non-payload metadata markers.
pub(crate) fn is_same_content(a: &[RepresentationMeta], b: &[RepresentationMeta]) -> bool {
    let mut ha = payload_reps(a).map(|rep| rep.blob_hash);
    let mut hb = payload_reps(b).map(|rep| rep.blob_hash);
    let (a0, b0) = (ha.next(), hb.next());
    let (a1, b1) = (ha.next(), hb.next());
    if a1.is_none() && b1.is_none() {
        return a0 == b0;
    }
    let mut va: Vec<ContentHash> = a0.into_iter().chain(a1).chain(ha).collect();
    let mut vb: Vec<ContentHash> = b0.into_iter().chain(b1).chain(hb).collect();
    if va.len() != vb.len() {
        return false;
    }
    va.sort_unstable();
    vb.sort_unstable();
    va == vb
}

/// The digest to know a clip by when `old` counted the address in. `None` when it did not, or counted
/// something else in too.
pub(crate) fn digest_without_address(
    old: ContentHash,
    formats: &[RepresentationMeta],
) -> Option<ContentHash> {
    let digest = |formats: Vec<&RepresentationMeta>| {
        let parts: Vec<u8> = formats.iter().flat_map(|rep| rep.blob_hash.0).collect();
        hash_bytes(&parts)
    };
    let kept: Vec<_> = content(formats).collect();
    let is_known = !kept.is_empty() && old == digest(formats.iter().collect());
    let new = digest(kept);
    (is_known && new != old).then_some(new)
}

/// Clip `seq` was just copied again as `copy`. If that was on a page, it now comes from there, by way
/// of the app used there. Other devices keep the page they were told of, where the words are too.
pub(crate) fn follow(tx: &Transaction<'_>, seq: i64, copy: &ClipItem) -> Result<(), StoreError> {
    let Some(site) = copy.source_url.as_deref().and_then(site_of) else {
        return Ok(());
    };
    let (before, formats): (Option<String>, String) = tx
        .prepare_cached("SELECT site, representations_json FROM items WHERE seq = ?1")?
        .query_row(params![seq], |r| Ok((r.get(0)?, r.get(1)?)))?;
    // An address kept among the formats is the old one.
    let mut formats: Vec<RepresentationMeta> = serde_json::from_str(&formats)?;
    let old: Vec<ContentHash> = formats
        .extract_if(.., |rep| rep.uti == SOURCE_URL_UTI)
        .map(|rep| rep.blob_hash)
        .filter(|hash| content(&copy.representations).all(|rep| rep.blob_hash != *hash))
        .collect();
    for hash in old {
        tx.execute(
            "INSERT OR IGNORE INTO pending_erase VALUES ('blob', ?1)",
            params![hash.to_hex()],
        )?;
        tx.execute(
            "DELETE FROM blob_refs WHERE item_seq = ?1 AND hash = ?2 AND role = 0",
            params![seq, hash.0],
        )?;
    }
    tx.prepare_cached(
        "UPDATE items SET source_url = ?1, site = ?2, source_bundle_id = ?3, source_name = ?4,
             representations_json = ?5
         WHERE seq = ?6",
    )?
    .execute(params![
        copy.source_url,
        site,
        copy.source_app.as_ref().map(|app| &app.bundle_id),
        copy.source_app.as_ref().map_or("", |app| &app.name),
        serde_json::to_string(&formats)?,
        seq
    ])?;
    match before {
        Some(before) if before != site => forget_site(tx, &before),
        _ => Ok(()),
    }
}

/// Finds the address among a clip's formats, using `read` for the content of those that may have it.
pub(crate) fn page_address<'a, K: Copy>(
    formats: impl Iterator<Item = (&'a str, K)> + Clone,
    read: impl Fn(K) -> Option<Cow<'a, [u8]>>,
) -> Option<String> {
    let content = |uti: &str| {
        let (_, key) = formats.clone().find(|(name, _)| *name == uti)?;
        read(key)
    };
    let given = content(SOURCE_URL_UTI).and_then(|bytes| {
        let address = String::from_utf8_lossy(&bytes);
        let address = address.trim_matches(|c: char| c.is_whitespace() || c == '\0');
        (!address.is_empty()).then(|| address.to_owned())
    });
    given
        .or_else(|| {
            // Other apps make archives too, of things that are not pages.
            let address = archived_address(&content(WEB_ARCHIVE_UTI)?)?;
            address.starts_with("http").then_some(address)
        })
        .filter(|address| address.len() <= MAX_ADDRESS_BYTES)
}

/// What the `site` column holds for this address.
pub(crate) fn site_of(address: &str) -> Option<String> {
    Page::parse(address).map(|page| page.site().to_owned())
}

/// `WebMainResource.WebResourceURL` in a web archive, which is a binary property list.
fn archived_address(archive: &[u8]) -> Option<String> {
    let list = PropertyList::open(archive)?;
    let main = list.value(list.root, "WebMainResource")?;
    list.text(list.value(main, "WebResourceURL")?)
}

/// Just enough of a reader for binary property lists to look a string up in nested dictionaries.
struct PropertyList<'a> {
    bytes: &'a [u8],
    /// Where each object starts.
    offsets: &'a [u8],
    offset_size: usize,
    reference_size: usize,
    root: usize,
}

impl<'a> PropertyList<'a> {
    fn open(bytes: &'a [u8]) -> Option<Self> {
        let (body, trailer) = bytes.split_last_chunk::<32>()?;
        if !body.starts_with(b"bplist00") {
            return None;
        }
        Some(Self {
            bytes: body,
            offsets: body.get(number(&trailer[24..])?..)?,
            offset_size: usize::from(trailer[6]),
            reference_size: usize::from(trailer[7]),
            root: number(&trailer[16..24])?,
        })
    }

    /// The type of object `index`, how many elements it has, and everything from the first of them.
    fn object(&self, index: usize) -> Option<(u8, usize, &'a [u8])> {
        let entry = nth(self.offsets, index, self.offset_size)?;
        let (&marker, rest) = self.bytes.get(number(entry)?..)?.split_first()?;
        let (kind, count) = (marker >> 4, usize::from(marker & 0xF));
        if count < 0xF {
            return Some((kind, count, rest));
        }
        let (&marker, rest) = rest.split_first()?;
        let size = 1usize.checked_shl(u32::from(marker & 0xF))?;
        Some((kind, number(rest.get(..size)?)?, rest.get(size..)?))
    }

    fn value(&self, dictionary: usize, key: &str) -> Option<usize> {
        let (0xD, count, references) = self.object(dictionary)? else {
            return None;
        };
        let reference = |at| number(nth(references, at, self.reference_size)?);
        let at = (0..count)
            .map_while(|at| Some((at, reference(at)?)))
            .find(|(_, name)| self.text(*name).as_deref() == Some(key))?
            .0;
        reference(count.checked_add(at)?)
    }

    fn text(&self, index: usize) -> Option<String> {
        match self.object(index)? {
            (0x5, count, rest) => String::from_utf8(rest.get(..count)?.to_vec()).ok(),
            (0x6, count, rest) => {
                let units = rest.get(..count.checked_mul(2)?)?.as_chunks::<2>().0;
                String::from_utf16(
                    &units
                        .iter()
                        .map(|u| u16::from_be_bytes(*u))
                        .collect::<Vec<_>>(),
                )
                .ok()
            }
            _ => None,
        }
    }
}

fn nth(entries: &[u8], index: usize, size: usize) -> Option<&[u8]> {
    let from = index.checked_mul(size)?;
    entries.get(from..from.checked_add(size)?)
}

fn number(big_endian: &[u8]) -> Option<usize> {
    if big_endian.is_empty() || big_endian.len() > 8 {
        return None;
    }
    let value = big_endian
        .iter()
        .fold(0u64, |value, byte| (value << 8) | u64::from(*byte));
    usize::try_from(value).ok()
}
