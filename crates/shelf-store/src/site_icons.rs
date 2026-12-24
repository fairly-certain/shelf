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
    /// Asked for without success. Not worth asking again before this time.
    NotUntil(u64),
    /// Never asked for.
    Unknown,
}

impl ShelfStore {
    /// What is known about the icon of `site`, as [`Page::site`](shelf_core::Page::site) names it.
    pub fn site_icon(&self, site: &str) -> Result<SiteIcon, StoreError> {
        let row: Option<(Option<String>, Option<i64>)> = self
            .conn
            .prepare_cached("SELECT icon_hash, retry_at_ms FROM site_icons WHERE site = ?1")?
            .query_row(params![site], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let Some((hash, retry_at_ms)) = row else {
            return Ok(SiteIcon::Unknown);
        };
        let hash = hash.and_then(|hash| ContentHash::from_str(&hash).ok());
        let retry_at_ms = retry_at_ms.and_then(|ms| u64::try_from(ms).ok());
        Ok(hash.map_or_else(
            || SiteIcon::NotUntil(retry_at_ms.unwrap_or(0)),
            SiteIcon::Here,
        ))
    }

    /// Keeps the icon of `site` from [`clean_icon`], or that there was none and when to ask again.
    /// Does nothing if the last clip from that site has been erased since. Returns the icon's hash.
    pub fn save_site_icon(
        &mut self,
        site: &str,
        icon: Result<Vec<u8>, u64>,
    ) -> Result<Option<ContentHash>, StoreError> {
        let (files, retry_at_ms) = match icon {
            Ok(webp) => (vec![self.blobs().stage_thumb(webp)], None),
            Err(retry_at_ms) => (Vec::new(), Some(to_i64(retry_at_ms))),
        };
        let hash = files.first().map(|file| file.hash());
        let tx = schema::begin_capture(&self.conn)?;
        let mut landing = Landing::plan(&tx, &files)?;
        if !has_clips(&tx, site)? {
            return Ok(None);
        }
        tx.prepare_cached(
            "INSERT OR REPLACE INTO site_icons (site, icon_hash, retry_at_ms) VALUES (?1, ?2, ?3)",
        )?
        .execute(params![site, hash.map(|hash| hash.to_hex()), retry_at_ms])?;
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
