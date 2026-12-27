//! The icons of sites that clips came from, kept once per site and only while a clip is from there.
//!
//! The list of sites is a list of places someone has been, so it goes when the clips do.

use std::io::Cursor;
use std::str::FromStr;

use image::imageops::FilterType;
use image::{ImageFormat, ImageReader, Limits};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use shelf_protocol::ContentHash;

use crate::StoreError;
use crate::blobs::ICON_EDGE_PX;
use crate::db::{ShelfStore, to_i64};
use crate::landing::{self, Landing};
use crate::schema;

/// The largest icon file worth reading. An `.ico` with every size in it is under half of this.
pub const MAX_SITE_ICON_BYTES: usize = 1024 * 1024;
/// The largest picture worth decoding. Icons made for phones are 512 pixels wide.
const MAX_SITE_ICON_EDGE_PX: u32 = 1024;

/// What is known about a site's icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SiteIcon {
    /// Held, as a picture [`BlobStore::get_thumb`](crate::BlobStore::get_thumb) returns.
    Here(ContentHash),
    /// Asked for without success.
    NotUntil(Wait),
    /// Never asked for.
    Unknown,
}

/// How long to leave a site alone that gave no icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Wait {
    pub until_ms: u64,
    /// Its name leads nowhere that everyone can go, so asking again would only tell a name server
    /// about it once more. Someone who has just been there is another matter.
    pub is_private: bool,
}

impl ShelfStore {
    /// What is known about the icon of `site`, as [`Page::site`](shelf_core::Page::site) names it.
    pub fn site_icon(&self, site: &str) -> Result<SiteIcon, StoreError> {
        let row: Option<(Option<String>, Option<i64>, bool)> = self
            .conn
            .prepare_cached(
                "SELECT icon_hash, retry_at_ms, is_private FROM site_icons WHERE site = ?1",
            )?
            .query_row(params![site], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()?;
        let Some((hash, retry_at_ms, is_private)) = row else {
            return Ok(SiteIcon::Unknown);
        };
        let hash = hash.and_then(|hash| ContentHash::from_str(&hash).ok());
        let until_ms = retry_at_ms.and_then(|ms| u64::try_from(ms).ok());
        let wait = Wait {
            until_ms: until_ms.unwrap_or(0),
            is_private,
        };
        Ok(hash.map_or(SiteIcon::NotUntil(wait), SiteIcon::Here))
    }

    /// Keeps the icon of `site` from [`clean_icon`], or that there was none and when to ask again.
    /// Does nothing if the last clip from that site has been erased since. Returns the icon's hash.
    pub fn save_site_icon(
        &mut self,
        site: &str,
        icon: Result<Vec<u8>, Wait>,
    ) -> Result<Option<ContentHash>, StoreError> {
        let (files, wait) = match icon {
            Ok(webp) => (vec![self.blobs().name_thumb(webp)], None),
            Err(wait) => (Vec::new(), Some(wait)),
        };
        let hash = files.first().map(|file| file.hash());
        let tx = schema::begin_capture(&self.conn, self.busy_wait)?;
        let mut landing = Landing::plan(&tx, &files)?;
        if !has_clips(&tx, site)? {
            return Ok(None);
        }
        tx.prepare_cached(
            "INSERT OR REPLACE INTO site_icons (site, icon_hash, retry_at_ms, is_private)
             VALUES (?1, ?2, ?3, ?4)",
        )?
        .execute(params![
            site,
            hash.map(|hash| hash.to_hex()),
            wait.map(|wait| to_i64(wait.until_ms)),
            wait.is_some_and(|wait| wait.is_private),
        ])?;
        landing.write(&tx, self.blobs())?;
        landing::commit(tx, landing)?;
        Ok(hash)
    }
}

/// Lets go of what is known about `site` when the clip just erased was the last one from there.
pub(crate) fn forget_site(tx: &Transaction<'_>, site: &str) -> Result<(), StoreError> {
    if !has_clips(tx, site)? {
        tx.prepare_cached(
            "INSERT OR IGNORE INTO pending_erase
             SELECT 'thumb', icon_hash FROM site_icons WHERE site = ?1 AND icon_hash IS NOT NULL",
        )?
        .execute(params![site])?;
        tx.prepare_cached("DELETE FROM site_icons WHERE site = ?1")?
            .execute(params![site])?;
    }
    Ok(())
}

fn has_clips(conn: &Connection, site: &str) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM items INDEXED BY idx_items_recency WHERE site = ?1)",
        )?
        .query_row(params![site], |r| r.get(0))?)
}

/// The colours of a picture [`BlobStore::get_thumb`](crate::BlobStore::get_thumb) returned: red,
/// green, blue and opacity for each dot, in sRGB.
#[must_use]
pub fn dots_of(picture: &[u8]) -> Option<Vec<[u8; 4]>> {
    let format = image::guess_format(picture).ok()?;
    let picture = image::load_from_memory_with_format(picture, format).ok()?;
    Some(picture.to_rgba8().pixels().map(|dot| dot.0).collect())
}

/// Turns whatever a site sent into a small WebP picture, or `None` if it is not a plain picture of a
/// sensible size. What it is called and what the server says it is count for nothing.
#[must_use]
pub fn clean_icon(sent: &[u8]) -> Option<Vec<u8>> {
    let format = image::guess_format(sent).ok()?;
    let is_plain = matches!(
        format,
        ImageFormat::Png
            | ImageFormat::Ico
            | ImageFormat::Jpeg
            | ImageFormat::Gif
            | ImageFormat::WebP
    );
    if !is_plain || sent.len() > MAX_SITE_ICON_BYTES {
        return None;
    }
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SITE_ICON_EDGE_PX);
    limits.max_image_height = Some(MAX_SITE_ICON_EDGE_PX);
    limits.max_alloc = Some(64 * 1024 * 1024);
    let mut reader = ImageReader::with_format(Cursor::new(sent), format);
    reader.limits(limits);
    let picture = reader.decode().ok()?;
    let picture = if picture.width().max(picture.height()) > ICON_EDGE_PX {
        picture.resize(ICON_EDGE_PX, ICON_EDGE_PX, FilterType::Triangle)
    } else {
        picture
    };
    // Some sites answer with an empty picture where they have no icon.
    if picture.to_rgba8().pixels().all(|pixel| pixel.0[3] == 0) {
        return None;
    }
    let mut webp = Cursor::new(Vec::new());
    picture.write_to(&mut webp, ImageFormat::WebP).ok()?;
    Some(webp.into_inner())
}
