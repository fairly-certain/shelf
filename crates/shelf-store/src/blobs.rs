//! Content-addressed Zstd blob store (`blobs/<2>/<62>.zst`) and pre-sized WebP thumbnail cache
//! (`thumbs/<2>/<62>.webp`).

use std::fs::{self, File};
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};

use image::imageops::FilterType;
use image::{DynamicImage, ImageBuffer, ImageFormat as ImgCrateFormat, Pixel};
use shelf_core::hash_bytes;
use shelf_protocol::ContentHash;

use crate::StoreError;
use crate::durable::write_atomic;
use crate::schema::{ROLE_BLOB, ROLE_THUMB};

/// Maximum width or height in pixels for generated card thumbnails.
pub const MAX_THUMB_EDGE_PX: u32 = 480;
/// Zstd compression level balancing speed (~400 MB/s) and ratio.
const ZSTD_LEVEL: i32 = 3;

/// A blob or thumbnail ready to write, held back so one capture can flush all its files together.
#[derive(Debug)]
pub(crate) struct StagedFile {
    pub(crate) hash: ContentHash,
    /// [`ROLE_BLOB`] or [`ROLE_THUMB`].
    pub(crate) role: i64,
    pub(crate) path: PathBuf,
    pub(crate) bytes: Vec<u8>,
}

/// On-disk content-addressed storage for heavy pasteboard payloads and card thumbnails.
#[derive(Debug, Clone)]
pub struct BlobStore {
    blobs_dir: PathBuf,
    thumbs_dir: PathBuf,
}

impl BlobStore {
    /// Opens or creates `blobs/` and `thumbs/` under `root_dir`.
    pub fn open(root_dir: &Path) -> Result<Self, StoreError> {
        let blobs_dir = root_dir.join("blobs");
        let thumbs_dir = root_dir.join("thumbs");
        fs::create_dir_all(&blobs_dir)?;
        fs::create_dir_all(&thumbs_dir)?;
        Ok(Self {
            blobs_dir,
            thumbs_dir,
        })
    }

    /// Returns the sharded filesystem path for a raw compressed blob.
    #[must_use]
    pub fn blob_path(&self, hash: ContentHash) -> PathBuf {
        let hex = hash.to_hex();
        self.blobs_dir.join(&hex[..2]).join(format!("{hex}.zst"))
    }

    /// Returns the sharded filesystem path for a pre-sized WebP thumbnail.
    #[must_use]
    pub fn thumb_path(&self, hash: ContentHash) -> PathBuf {
        let hex = hash.to_hex();
        self.thumbs_dir.join(&hex[..2]).join(format!("{hex}.webp"))
    }

    /// Deduplicates, Zstd-compresses, and atomically persists `raw` bytes.
    pub fn put_blob(&self, raw: &[u8]) -> Result<ContentHash, StoreError> {
        let staged = self.stage_blob(raw)?;
        write_unless_present(&staged)?;
        Ok(staged.hash)
    }

    /// Hashes and compresses `raw` without touching the disk.
    pub(crate) fn stage_blob(&self, raw: &[u8]) -> Result<StagedFile, StoreError> {
        let hash = hash_bytes(raw);
        let bytes = zstd::bulk::compress(raw, ZSTD_LEVEL)
            .map_err(|e| StoreError::Compression(e.to_string()))?;
        Ok(StagedFile {
            hash,
            role: ROLE_BLOB,
            path: self.blob_path(hash),
            bytes,
        })
    }

    /// Names WebP bytes by their hash without touching the disk.
    pub(crate) fn stage_thumb(&self, webp: Vec<u8>) -> StagedFile {
        let hash = hash_bytes(&webp);
        StagedFile {
            hash,
            role: ROLE_THUMB,
            path: self.thumb_path(hash),
            bytes: webp,
        }
    }

    /// Reads and Zstd-decompresses the blob identified by `hash`.
    pub fn get_blob(&self, hash: ContentHash) -> Result<Option<Vec<u8>>, StoreError> {
        let path = self.blob_path(hash);
        if !path.exists() {
            return Ok(None);
        }
        let compressed = fs::read(&path)?;
        let decoded = zstd::stream::decode_all(Cursor::new(compressed))
            .map_err(|e| StoreError::Compression(e.to_string()))?;
        Ok(Some(decoded))
    }

    /// Reads and Zstd-decompresses at most `max_bytes` of the blob identified by `hash`,
    /// streaming directly from disk so huge blobs never allocate unbounded RAM.
    ///
    /// Returns `Ok(Some((bytes, truncated)))` where `truncated` is `true` if more decompressed
    /// bytes existed past `max_bytes`.
    pub fn get_blob_prefix(
        &self,
        hash: ContentHash,
        max_bytes: usize,
    ) -> Result<Option<(Vec<u8>, bool)>, StoreError> {
        let path = self.blob_path(hash);
        if !path.exists() {
            return Ok(None);
        }
        let file = File::open(&path)?;
        let decoder =
            zstd::stream::Decoder::new(file).map_err(|e| StoreError::Compression(e.to_string()))?;
        let cap = max_bytes.saturating_add(1);
        let mut buf = Vec::with_capacity(cap.min(64 * 1024));
        decoder
            .take(cap as u64)
            .read_to_end(&mut buf)
            .map_err(|e| StoreError::Compression(e.to_string()))?;
        let truncated = buf.len() > max_bytes;
        if truncated {
            buf.truncate(max_bytes);
        }
        Ok(Some((buf, truncated)))
    }

    /// Checks whether a blob exists on disk without reading or decompressing it.
    #[must_use]
    pub fn has_blob(&self, hash: ContentHash) -> bool {
        self.blob_path(hash).exists()
    }

    /// Stores raw pre-encoded WebP thumbnail bytes directly (e.g. for app icons or pre-rendered
    /// thumbnails).
    pub fn put_thumb_bytes(&self, webp_bytes: &[u8]) -> Result<ContentHash, StoreError> {
        let staged = self.stage_thumb(webp_bytes.to_vec());
        write_unless_present(&staged)?;
        Ok(staged.hash)
    }

    /// Decodes a raster image (PNG, JPEG, WebP, GIF, TIFF, BMP), resizes it cleanly so its longest
    /// edge is at most [`MAX_THUMB_EDGE_PX`], encodes it as WebP, and stores it deduplicated.
    ///
    /// Returns `(thumb_hash, original_width, original_height)`.
    pub fn generate_image_thumb(
        &self,
        raw_image: &[u8],
    ) -> Result<(ContentHash, u32, u32), StoreError> {
        let (staged, orig_w, orig_h) = self.stage_image_thumb(raw_image)?;
        write_unless_present(&staged)?;
        Ok((staged.hash, orig_w, orig_h))
    }

    /// [`Self::generate_image_thumb`] without touching the disk.
    pub(crate) fn stage_image_thumb(
        &self,
        raw_image: &[u8],
    ) -> Result<(StagedFile, u32, u32), StoreError> {
        let decoded =
            image::load_from_memory(raw_image).map_err(|e| StoreError::Image(e.to_string()))?;
        let orig_w = decoded.width();
        let orig_h = decoded.height();

        let resized = if orig_w > MAX_THUMB_EDGE_PX || orig_h > MAX_THUMB_EDGE_PX {
            shrink(&decoded)
        } else {
            decoded
        };

        let mut buf = Cursor::new(Vec::new());
        resized
            .write_to(&mut buf, ImgCrateFormat::WebP)
            .map_err(|e| StoreError::Image(e.to_string()))?;
        Ok((self.stage_thumb(buf.into_inner()), orig_w, orig_h))
    }

    /// Reads raw WebP thumbnail bytes from `thumbs/` if present.
    pub fn get_thumb(&self, hash: ContentHash) -> Result<Option<Vec<u8>>, StoreError> {
        let path = self.thumb_path(hash);
        if !path.exists() {
            return Ok(None);
        }
        Ok(Some(fs::read(&path)?))
    }
}

/// Fits a picture into [`MAX_THUMB_EDGE_PX`]. Averages whole blocks of pixels down to at least twice
/// that, then lets the smooth filter finish, which on its own reads every pixel several times over.
fn shrink(picture: &DynamicImage) -> DynamicImage {
    let longest = picture.width().max(picture.height());
    let fit = |edge: u32| {
        let scaled = f64::from(edge) * f64::from(MAX_THUMB_EDGE_PX) / f64::from(longest);
        (scaled.round() as u32).max(1)
    };
    let (width, height) = (fit(picture.width()), fit(picture.height()));
    let block = longest / (2 * MAX_THUMB_EDGE_PX);
    let averaged = match picture {
        _ if block < 2 => None,
        DynamicImage::ImageRgb8(p) => average_blocks::<_, 3>(p, block).map(DynamicImage::from),
        DynamicImage::ImageRgba8(p) => average_blocks::<_, 4>(p, block).map(DynamicImage::from),
        _ => None,
    };
    averaged
        .as_ref()
        .unwrap_or(picture)
        .resize_exact(width, height, FilterType::Triangle)
}

/// Replaces each `block` by `block` square with its average. `N` is the bytes in a pixel.
fn average_blocks<P: Pixel<Subpixel = u8>, const N: usize>(
    picture: &ImageBuffer<P, Vec<u8>>,
    block: u32,
) -> Option<ImageBuffer<P, Vec<u8>>> {
    let (width, height) = (
        picture.width().div_ceil(block),
        picture.height().div_ceil(block),
    );
    let block = block as usize;
    let row_bytes = picture.width() as usize * N;
    let mut out = Vec::with_capacity(width as usize * height as usize * N);
    let mut sums = vec![[0u32; N]; width as usize];
    for rows in picture.as_raw().chunks(row_bytes * block) {
        sums.fill([0; N]);
        for row in rows.chunks_exact(row_bytes) {
            for (sum, pixels) in sums.iter_mut().zip(row.chunks(block * N)) {
                for pixel in pixels.as_chunks::<N>().0 {
                    for (total, byte) in sum.iter_mut().zip(pixel) {
                        *total += u32::from(*byte);
                    }
                }
            }
        }
        let deep = rows.len() / row_bytes;
        for (sum, across) in sums.iter().zip(row_widths(picture.width() as usize, block)) {
            let count = (deep * across) as u32;
            out.extend(sum.iter().map(|total| ((total + count / 2) / count) as u8));
        }
    }
    ImageBuffer::from_raw(width, height, out)
}

/// How many pixels each block spans across a row. The last may be narrower.
fn row_widths(width: usize, block: usize) -> impl Iterator<Item = usize> {
    (0..width)
        .step_by(block)
        .map(move |at| block.min(width - at))
}

/// Writes `staged` unless the same bytes are already there. The contents are compared because a
/// power cut during an earlier capture can leave a damaged file under the right name.
fn write_unless_present(staged: &StagedFile) -> Result<(), StoreError> {
    if fs::read(&staged.path).is_ok_and(|existing| existing == staged.bytes) {
        return Ok(());
    }
    write_atomic(&staged.path, &staged.bytes)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    #[test]
    fn blob_store_deduplicates_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::open(dir.path()).unwrap();

        let payload = b"repeated clipboard payload ".repeat(500);
        let h1 = store.put_blob(&payload).unwrap();
        let h2 = store.put_blob(&payload).unwrap();
        assert_eq!(h1, h2);
        assert!(store.has_blob(h1));

        let on_disk_size = fs::metadata(store.blob_path(h1)).unwrap().len();
        assert!(on_disk_size < payload.len() as u64 / 5);

        let restored = store.get_blob(h1).unwrap().unwrap();
        assert_eq!(restored, payload);

        let (prefix, truncated) = store.get_blob_prefix(h1, 64).unwrap().unwrap();
        assert!(truncated);
        assert_eq!(prefix, &payload[..64]);

        let (full, truncated_full) = store.get_blob_prefix(h1, payload.len()).unwrap().unwrap();
        assert!(!truncated_full);
        assert_eq!(full, payload);
    }

    #[test]
    fn thumbnailer_downscales_large_png_to_compact_webp() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::open(dir.path()).unwrap();

        let img = ImageBuffer::from_fn(960, 600, |x, y| {
            Rgba([(x % 256) as u8, (y % 256) as u8, 128, 255])
        });
        let mut png_buf = Cursor::new(Vec::new());
        img.write_to(&mut png_buf, ImgCrateFormat::Png).unwrap();
        let png_bytes = png_buf.into_inner();

        let (thumb_hash, orig_w, orig_h) = store.generate_image_thumb(&png_bytes).unwrap();
        assert_eq!((orig_w, orig_h), (960, 600));

        let webp_bytes = store.get_thumb(thumb_hash).unwrap().unwrap();
        let decoded = image::load_from_memory(&webp_bytes).unwrap();
        assert!(decoded.width() <= MAX_THUMB_EDGE_PX);
        assert!(decoded.height() <= MAX_THUMB_EDGE_PX);
        assert_eq!(decoded.width(), 480);
        assert_eq!(decoded.height(), 300);
    }

    /// The quick way must look like the slow way. An uneven last block moves the far edge by a third
    /// of a thumbnail pixel at most, which here is worth up to 9 levels of 255.
    #[test]
    fn a_thumbnail_looks_like_the_whole_picture_shrunk_smoothly() {
        for (width, height, alpha) in [(3_456, 2_234, 255), (1_000, 2_999, 255), (2_880, 30, 128)] {
            let picture = ImageBuffer::from_fn(width, height, |x, y| {
                let wave = |n: u32| (127.0 + 120.0 * (f64::from(n) / 40.0).sin()) as u8;
                Rgba([wave(x), wave(y), wave(x + y), alpha])
            });
            let picture = DynamicImage::from(picture);
            let slow = picture.resize(MAX_THUMB_EDGE_PX, MAX_THUMB_EDGE_PX, FilterType::Triangle);
            for picture in [picture.clone(), DynamicImage::from(picture.to_rgb8())] {
                let quick = shrink(&picture);
                assert_eq!(
                    (quick.width(), quick.height()),
                    (slow.width(), slow.height())
                );
                let (quick, slow) = (quick.to_rgb8(), slow.to_rgb8());
                let furthest = quick
                    .iter()
                    .zip(slow.iter())
                    .map(|(a, b)| a.abs_diff(*b))
                    .max();
                assert!(furthest.unwrap() <= 10, "{width}x{height}: {furthest:?}");
            }
        }
    }
}
