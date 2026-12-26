//! Content-addressed Zstd blob store (`blobs/<2>/<62>.zst`) and pre-sized WebP thumbnail cache
//! (`thumbs/<2>/<62>.webp`).

use std::borrow::Cow;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Cursor, Read};
use std::path::{Path, PathBuf};

use image::imageops::FilterType;
use image::{DynamicImage, ImageBuffer, ImageFormat as ImgCrateFormat, ImageReader, Limits, Pixel};
use rusqlite::Connection;
use shelf_core::hash_bytes;
use shelf_protocol::ContentHash;

use crate::StoreError;
use crate::erase::is_referenced;
use crate::schema::{ROLE_BLOB, ROLE_THUMB};

#[path = "image_header.rs"]
pub(crate) mod image_header;

/// Maximum width or height in pixels for generated card thumbnails.
pub const MAX_THUMB_EDGE_PX: u32 = 480;
/// Maximum raw byte size stored directly inside SQLite's `inline_blobs` table instead of a file
/// in `blobs/`.
pub const INLINE_BLOB_MAX_BYTES: usize = 4_096;
/// Zstd frame magic header bytes (RFC 8878).
pub(crate) const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
/// Longest edge of the icons kept for apps and sites.
pub(crate) const ICON_EDGE_PX: u32 = 64;
/// Zstd compression level balancing speed (~400 MB/s) and ratio.
const ZSTD_LEVEL: i32 = 3;

/// Returns `true` when `raw` starts with a magic header for an already-compressed media or archive
/// container where Zstd wastes CPU for near-zero size reduction.
pub(crate) fn is_incompressible_media(raw: &[u8]) -> bool {
    raw.starts_with(b"\x89PNG\r\n\x1a\n")
        || raw.starts_with(b"\xFF\xD8\xFF")
        || (raw.len() >= 12 && &raw[..4] == b"RIFF" && &raw[8..12] == b"WEBP")
        || raw.starts_with(b"GIF87a")
        || raw.starts_with(b"GIF89a")
        || raw.starts_with(b"PK\x03\x04")
        || (raw.len() >= 8 && &raw[4..8] == b"ftyp")
}

/// A blob or thumbnail ready to write. Only the store writes it, in the transaction that adds or
/// finds the clip it belongs to, so an erase can never be followed by a file it did not see.
#[derive(Debug)]
pub struct StagedFile {
    pub(crate) hash: ContentHash,
    /// [`ROLE_BLOB`] or [`ROLE_THUMB`].
    pub(crate) role: i64,
    pub(crate) path: PathBuf,
    pub(crate) bytes: Vec<u8>,
    /// When `true`, `bytes` are raw (uncompressed) and land in SQLite's `inline_blobs` table.
    pub(crate) inline: bool,
}

impl StagedFile {
    /// Digest of the content, by which clips refer to it.
    #[must_use]
    pub const fn hash(&self) -> ContentHash {
        self.hash
    }

    /// Bytes this will take in storage.
    #[must_use]
    pub const fn stored_len(&self) -> usize {
        self.bytes.len()
    }

    /// Whether this staged representation will be stored inline in SQLite rather than on disk.
    #[must_use]
    pub const fn is_inline(&self) -> bool {
        self.inline
    }

    /// Prepared bytes (raw for inline/incompressible media, Zstd-compressed otherwise).
    #[must_use]
    pub fn stored_bytes(&self) -> &[u8] {
        &self.bytes
    }
}

/// Borrowed or owned staged payload used by `ingest` so inline clips and incompressible media
/// (PNG, JPEG, WebP, GIF, ZIP, HEIC) write directly from caller buffers with zero copy.
#[derive(Debug)]
pub(crate) struct StagedBorrow<'a> {
    pub(crate) hash: ContentHash,
    pub(crate) role: i64,
    pub(crate) path: PathBuf,
    pub(crate) bytes: Cow<'a, [u8]>,
    pub(crate) inline: bool,
}

impl From<StagedFile> for StagedBorrow<'static> {
    fn from(file: StagedFile) -> Self {
        Self {
            hash: file.hash,
            role: file.role,
            path: file.path,
            bytes: Cow::Owned(file.bytes),
            inline: file.inline,
        }
    }
}

/// Read-only view implemented by owned [`StagedFile`] and zero-copy [`StagedBorrow`].
pub(crate) trait StagedView {
    fn hash(&self) -> ContentHash;
    fn role(&self) -> i64;
    fn path(&self) -> &Path;
    fn bytes(&self) -> &[u8];
    fn inline(&self) -> bool;
}

impl StagedView for StagedFile {
    fn hash(&self) -> ContentHash {
        self.hash
    }

    fn role(&self) -> i64 {
        self.role
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    fn inline(&self) -> bool {
        self.inline
    }
}

impl StagedView for StagedBorrow<'_> {
    fn hash(&self) -> ContentHash {
        self.hash
    }

    fn role(&self) -> i64 {
        self.role
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn bytes(&self) -> &[u8] {
        self.bytes.as_ref()
    }

    fn inline(&self) -> bool {
        self.inline
    }
}

/// On-disk content-addressed storage for heavy pasteboard payloads and card thumbnails.
#[derive(Debug, Clone)]
pub struct BlobStore {
    blobs_dir: PathBuf,
    thumbs_dir: PathBuf,
    unfinished_dir: PathBuf,
    /// Whether a written file waits until the drive has it. Always true outside tests.
    pub(crate) reach_drive: bool,
}

impl BlobStore {
    /// Opens or creates `blobs/` and `thumbs/` under `root_dir`.
    pub fn open(root_dir: &Path) -> Result<Self, StoreError> {
        let blobs_dir = root_dir.join("blobs");
        let thumbs_dir = root_dir.join("thumbs");
        fs::create_dir_all(&blobs_dir)?;
        let unfinished_dir = root_dir.join("unfinished");
        fs::create_dir_all(&thumbs_dir)?;
        fs::create_dir_all(&unfinished_dir)?;
        Ok(Self {
            blobs_dir,
            thumbs_dir,
            unfinished_dir,
            reach_drive: true,
        })
    }

    /// Where a file is until all of it is written. Only the holder of the database's write lock has
    /// files here, so whatever that holder finds was left by a process that was killed.
    pub(crate) fn unfinished_dir(&self) -> &Path {
        &self.unfinished_dir
    }

    pub(crate) fn has_unfinished(&self) -> bool {
        fs::read_dir(&self.unfinished_dir).is_ok_and(|mut files| files.next().is_some())
    }

    /// Removes what killed processes left, including any file moved into `blobs/` or `thumbs/`
    /// whose transaction never committed (tracked by `.ref` markers). Call it with the write lock
    /// held.
    pub(crate) fn clear_unfinished(&self, conn: &Connection) -> Result<(), StoreError> {
        for file in fs::read_dir(&self.unfinished_dir)? {
            let path = file?.path();
            if path.extension().and_then(|e| e.to_str()) == Some("ref")
                && let Ok(text) = fs::read_to_string(&path)
            {
                for line in text.lines() {
                    let Some((kind, hex)) = line.split_once(' ') else {
                        continue;
                    };
                    let role = match kind {
                        "blob" => ROLE_BLOB,
                        "thumb" => ROLE_THUMB,
                        _ => continue,
                    };
                    let Ok(hash) = hex.parse::<ContentHash>() else {
                        continue;
                    };
                    if !is_referenced(conn, hash, role)? {
                        let target = if role == ROLE_BLOB {
                            self.blob_path(hash)
                        } else {
                            self.thumb_path(hash)
                        };
                        match fs::remove_file(target) {
                            Ok(()) => {}
                            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                            Err(err) => return Err(err.into()),
                        }
                    }
                }
            }
            match fs::remove_file(path) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
        }
        Ok(())
    }

    /// Removes what older versions left when they were killed: they wrote beside the finished files
    /// and without the lock, so one that is still running may own the newest.
    pub(crate) fn clear_unfinished_by_older_versions(&self) {
        for (_, file) in self.stored_files() {
            let name = file.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') && name.ends_with(".tmp") && is_older_than(&file, 60) {
                drop(fs::remove_file(file.path()));
            }
        }
    }

    /// Everything in `blobs/` and `thumbs/`, with the role of its folder.
    fn stored_files(&self) -> impl Iterator<Item = (i64, fs::DirEntry)> {
        let entries = |dir: &Path| fs::read_dir(dir).into_iter().flatten().flatten();
        [(ROLE_BLOB, &self.blobs_dir), (ROLE_THUMB, &self.thumbs_dir)]
            .into_iter()
            .flat_map(move |(role, dir)| entries(dir).map(move |shard| (role, shard)))
            .flat_map(move |(role, shard)| entries(&shard.path()).map(move |file| (role, file)))
    }

    /// The content that was already here an hour ago, by hash and role, as far as `is_wanted` says.
    /// An older version that is still running may be about to add the clip a newer file is for.
    pub(crate) fn settled_content(
        &self,
        mut is_wanted: impl FnMut(ContentHash, i64) -> Result<bool, StoreError>,
    ) -> Result<Vec<(ContentHash, i64)>, StoreError> {
        let mut found = Vec::new();
        for (role, file) in self.stored_files() {
            let name = file.path();
            let hash = name
                .file_stem()
                .and_then(|stem| stem.to_str()?.parse().ok());
            if let Some(hash) = hash
                && is_wanted(hash, role)?
                && is_older_than(&file, 3_600)
            {
                found.push((hash, role));
            }
        }
        Ok(found)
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

    /// Hashes and prepares `raw` without touching the disk.
    ///
    /// Small payloads (`<= INLINE_BLOB_MAX_BYTES`) stay raw and are marked inline for SQLite's
    /// `inline_blobs` table. Already-compressed media/archive payloads stay raw on disk. All other
    /// payloads are Zstd-compressed.
    pub fn stage_blob(&self, raw: &[u8]) -> Result<StagedFile, StoreError> {
        self.stage_blob_inner(raw, false)
    }

    /// Like [`Self::stage_blob`], but borrows inline and incompressible media payloads directly
    /// without cloning them and skips building an unused filesystem path for inline blobs.
    pub(crate) fn stage_blob_for_ingest<'a>(
        &self,
        raw: &'a [u8],
    ) -> Result<StagedBorrow<'a>, StoreError> {
        let hash = hash_bytes(raw);
        let inline = raw.len() <= INLINE_BLOB_MAX_BYTES;
        let bytes = if inline || is_incompressible_media(raw) {
            Cow::Borrowed(raw)
        } else {
            Cow::Owned(
                zstd::bulk::compress(raw, ZSTD_LEVEL)
                    .map_err(|e| StoreError::Compression(e.to_string()))?,
            )
        };
        let path = if inline {
            PathBuf::new()
        } else {
            self.blob_path(hash)
        };
        Ok(StagedBorrow {
            hash,
            role: ROLE_BLOB,
            path,
            bytes,
            inline,
        })
    }

    fn stage_blob_inner(
        &self,
        raw: &[u8],
        omit_inline_path: bool,
    ) -> Result<StagedFile, StoreError> {
        let hash = hash_bytes(raw);
        let inline = raw.len() <= INLINE_BLOB_MAX_BYTES;
        let bytes = if inline || is_incompressible_media(raw) {
            raw.to_vec()
        } else {
            zstd::bulk::compress(raw, ZSTD_LEVEL)
                .map_err(|e| StoreError::Compression(e.to_string()))?
        };
        let path = if inline && omit_inline_path {
            PathBuf::new()
        } else {
            self.blob_path(hash)
        };
        Ok(StagedFile {
            hash,
            role: ROLE_BLOB,
            path,
            bytes,
            inline,
        })
    }

    /// Names a thumbnail or icon another device made by its hash, without touching the disk.
    /// Returns `None` for anything but a picture such as Shelf makes itself.
    #[must_use]
    pub fn stage_thumb(&self, webp: Vec<u8>) -> Option<StagedFile> {
        let mut limits = Limits::default();
        limits.max_image_width = Some(MAX_THUMB_EDGE_PX);
        limits.max_image_height = Some(MAX_THUMB_EDGE_PX);
        let mut reader = ImageReader::with_format(Cursor::new(&webp), ImgCrateFormat::WebP);
        reader.limits(limits);
        reader.decode().ok()?;
        Some(self.name_thumb(webp))
    }

    /// Names a picture Shelf has just made itself.
    pub(crate) fn name_thumb(&self, webp: Vec<u8>) -> StagedFile {
        let hash = hash_bytes(&webp);
        StagedFile {
            hash,
            role: ROLE_THUMB,
            path: self.thumb_path(hash),
            bytes: webp,
            inline: false,
        }
    }

    /// Reads the blob identified by `hash`, decompressing only when the stored bytes carry the
    /// Zstd frame magic header. Whose it is matters to everyone but the store itself, so others go
    /// through [`crate::ShelfStore::content`].
    pub(crate) fn get_blob(&self, hash: ContentHash) -> Result<Option<Vec<u8>>, StoreError> {
        if !self.has_blob(hash) {
            return Ok(None);
        }
        let stored = fs::read(self.blob_path(hash))?;
        if stored.starts_with(&ZSTD_MAGIC) {
            let decoded = zstd::stream::decode_all(Cursor::new(stored))
                .map_err(|e| StoreError::Compression(e.to_string()))?;
            Ok(Some(decoded))
        } else if hash_bytes(&stored) == hash {
            Ok(Some(stored))
        } else {
            Err(StoreError::Compression(
                "stored blob failed integrity check".to_owned(),
            ))
        }
    }

    /// Reads at most `max_bytes` of the blob identified by `hash`, streaming directly from disk
    /// (and decompressing only when the stored bytes carry the Zstd frame magic header) so huge
    /// blobs never allocate unbounded RAM.
    ///
    /// Returns `Ok(Some((bytes, truncated)))` where `truncated` is `true` if more bytes existed
    /// past `max_bytes`.
    pub(crate) fn get_blob_prefix(
        &self,
        hash: ContentHash,
        max_bytes: usize,
    ) -> Result<Option<(Vec<u8>, bool)>, StoreError> {
        if !self.has_blob(hash) {
            return Ok(None);
        }
        let file = File::open(self.blob_path(hash))?;
        let mut reader = BufReader::new(file);
        let is_zstd = reader.fill_buf()?.starts_with(&ZSTD_MAGIC);
        let cap = max_bytes.saturating_add(1);
        let mut buf = Vec::with_capacity(cap.min(64 * 1024));
        if is_zstd {
            let decoder = zstd::stream::Decoder::with_buffer(reader)
                .map_err(|e| StoreError::Compression(e.to_string()))?;
            decoder
                .take(cap as u64)
                .read_to_end(&mut buf)
                .map_err(|e| StoreError::Compression(e.to_string()))?;
        } else {
            reader.take(cap as u64).read_to_end(&mut buf)?;
        }
        let truncated = buf.len() > max_bytes;
        if truncated {
            buf.truncate(max_bytes);
        }
        Ok(Some((buf, truncated)))
    }

    /// Checks whether a blob exists on disk without reading or decompressing it.
    #[must_use]
    pub fn has_blob(&self, hash: ContentHash) -> bool {
        self.has(hash, ROLE_BLOB)
    }

    /// Checks whether a non-empty thumbnail exists on disk without reading it.
    #[must_use]
    pub fn has_thumb(&self, hash: ContentHash) -> bool {
        self.has(hash, ROLE_THUMB)
    }

    /// Whether the file is on disk in the folder for its role. An empty one holds no content: it is
    /// what a damaged disk leaves, and its content is as gone as if there were no file.
    pub(crate) fn has(&self, hash: ContentHash, role: i64) -> bool {
        let path = if role == ROLE_BLOB {
            self.blob_path(hash)
        } else {
            self.thumb_path(hash)
        };
        fs::metadata(path).is_ok_and(|meta| meta.len() > 0)
    }

    /// Decodes a raster image (PNG, JPEG, WebP, GIF, TIFF, BMP) and re-encodes it as WebP with its
    /// longest edge at most [`MAX_THUMB_EDGE_PX`], without touching the disk.
    ///
    /// Returns `(thumbnail, original_width, original_height)`.
    pub fn stage_image_thumb(
        &self,
        raw_image: &[u8],
    ) -> Result<(StagedFile, u32, u32), StoreError> {
        self.stage_scaled(raw_image, MAX_THUMB_EDGE_PX)
    }

    /// Re-encodes an app's icon at the size cards show it, without touching the disk.
    pub fn stage_app_icon(&self, raw_icon: &[u8]) -> Result<StagedFile, StoreError> {
        Ok(self.stage_scaled(raw_icon, ICON_EDGE_PX)?.0)
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "home(image-decode): fallback when streaming PNG downscaler does not handle format"
    )]
    fn stage_scaled(
        &self,
        raw_image: &[u8],
        edge: u32,
    ) -> Result<(StagedFile, u32, u32), StoreError> {
        let (resized, width, height) =
            if let Some(fast) = image_header::stream_downscale_png(raw_image, edge) {
                fast
            } else {
                let decoded = image::load_from_memory(raw_image)
                    .map_err(|e| StoreError::Image(e.to_string()))?;
                let (width, height) = (decoded.width(), decoded.height());
                let resized = if width > edge || height > edge {
                    shrink(&decoded, edge)
                } else {
                    decoded
                };
                (resized, width, height)
            };
        let cap = if u64::from(resized.width()) * u64::from(resized.height()) > 64 * 64 {
            64 * 1024
        } else {
            8 * 1024
        };
        let mut buf = Cursor::new(Vec::with_capacity(cap));
        resized
            .write_to(&mut buf, ImgCrateFormat::WebP)
            .map_err(|e| StoreError::Image(e.to_string()))?;
        Ok((self.name_thumb(buf.into_inner()), width, height))
    }

    /// Reads raw WebP thumbnail bytes from `thumbs/` if present.
    pub fn get_thumb(&self, hash: ContentHash) -> Result<Option<Vec<u8>>, StoreError> {
        if !self.has(hash, ROLE_THUMB) {
            return Ok(None);
        }
        Ok(Some(fs::read(self.thumb_path(hash))?))
    }
}

fn is_older_than(file: &fs::DirEntry, secs: u64) -> bool {
    let modified = file.metadata().and_then(|meta| meta.modified());
    modified.is_ok_and(|at| at.elapsed().is_ok_and(|age| age.as_secs() > secs))
}

/// Fits a picture into `edge` by `edge`. Averages whole blocks of pixels down to at least twice that,
/// then lets the smooth filter finish, which on its own reads every pixel several times over.
fn shrink(picture: &DynamicImage, edge: u32) -> DynamicImage {
    let longest = picture.width().max(picture.height());
    let fit = |side: u32| {
        let scaled = f64::from(side) * f64::from(edge) / f64::from(longest);
        (scaled.round() as u32).max(1)
    };
    let (width, height) = (fit(picture.width()), fit(picture.height()));
    let block = longest / (2 * edge);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::durable::write_atomic;
    use image::Rgba;

    fn put(staged: &StagedFile) -> ContentHash {
        write_atomic(&staged.path, &staged.bytes).unwrap();
        staged.hash
    }

    #[test]
    fn blobs_are_compressed_and_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::open(dir.path()).unwrap();

        let payload = b"repeated clipboard payload ".repeat(500);
        let h1 = put(&store.stage_blob(&payload).unwrap());
        assert_eq!(h1, hash_bytes(&payload));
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
    fn incompressible_media_skips_zstd_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::open(dir.path()).unwrap();

        let pad = vec![0xAB; INLINE_BLOB_MAX_BYTES + 256];
        let cases: Vec<Vec<u8>> = vec![
            [b"\x89PNG\r\n\x1a\n".as_slice(), &pad].concat(),
            [b"\xFF\xD8\xFF\xE0".as_slice(), &pad].concat(),
            [b"RIFF\x00\x00\x00\x00WEBP".as_slice(), &pad].concat(),
            [b"GIF89a".as_slice(), &pad].concat(),
            [b"GIF87a".as_slice(), &pad].concat(),
            [b"PK\x03\x04".as_slice(), &pad].concat(),
            [b"\x00\x00\x00\x18ftypisom".as_slice(), &pad].concat(),
        ];
        for raw in cases {
            let staged = store.stage_blob(&raw).unwrap();
            assert!(!staged.is_inline());
            assert_eq!(staged.bytes, raw);
            let h = put(&staged);
            assert_eq!(store.get_blob(h).unwrap().unwrap(), raw);
            let (prefix, truncated) = store.get_blob_prefix(h, 32).unwrap().unwrap();
            assert!(truncated);
            assert_eq!(prefix, &raw[..32]);
        }

        // Tiny payloads stay raw and are marked inline.
        let tiny = b"hello inline";
        let staged_tiny = store.stage_blob(tiny).unwrap();
        assert!(staged_tiny.is_inline());
        assert_eq!(staged_tiny.bytes, tiny);
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test: verifies WebP thumbnail decodes cleanly"
    )]
    fn thumbnailer_downscales_large_png_to_compact_webp() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::open(dir.path()).unwrap();

        let img = ImageBuffer::from_fn(960, 600, |x, y| {
            Rgba([(x % 256) as u8, (y % 256) as u8, 128, 255])
        });
        let mut png_buf = Cursor::new(Vec::new());
        img.write_to(&mut png_buf, ImgCrateFormat::Png).unwrap();
        let png_bytes = png_buf.into_inner();

        let (thumb, orig_w, orig_h) = store.stage_image_thumb(&png_bytes).unwrap();
        let thumb_hash = put(&thumb);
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
                let quick = shrink(&picture, MAX_THUMB_EDGE_PX);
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
