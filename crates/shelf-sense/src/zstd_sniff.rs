//! Zstd magic-header sniffing and image format extension detection.
//!
//! Shelf stores some image blobs as raw PNG/JPEG/WebP bytes under `.zst` filenames (notably on
//! Linux) and Zstd-compresses others (notably on macOS). Always sniff the magic header before
//! decoding and enforce a strict decompression ceiling to prevent zip-bomb OOMs.

use std::borrow::Cow;
use std::io::{Cursor, Read};

use crate::SenseError;

/// RFC 8878 Zstd frame magic header.
pub const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
/// Default ceiling for decompressed image bytes (64 MiB).
pub const MAX_DECOMPRESSED_BYTES: usize = 64 * 1024 * 1024;

/// Returns `true` when `bytes` begins with the Zstd frame magic header.
#[must_use]
pub fn is_zstd(bytes: &[u8]) -> bool {
    bytes.starts_with(&ZSTD_MAGIC)
}

/// Decompresses `bytes` when it starts with [`ZSTD_MAGIC`], enforcing `max_bytes`.
/// Non-Zstd buffers are returned borrowed with zero allocation.
pub fn decode_if_zstd(bytes: &[u8], max_bytes: usize) -> Result<Cow<'_, [u8]>, SenseError> {
    if !is_zstd(bytes) {
        return Ok(Cow::Borrowed(bytes));
    }
    let decoder = zstd::stream::Decoder::new(Cursor::new(bytes))
        .map_err(|e| SenseError::Decompress(e.to_string()))?;
    let cap = max_bytes.saturating_add(1);
    let mut out = Vec::new();
    decoder
        .take(cap as u64)
        .read_to_end(&mut out)
        .map_err(|e| SenseError::Decompress(e.to_string()))?;
    if out.len() > max_bytes {
        return Err(SenseError::Decompress(format!(
            "decompressed image exceeded {max_bytes} byte limit"
        )));
    }
    Ok(Cow::Owned(out))
}

/// Infers an image file extension from magic bytes so Vision / image decoders pick the right codec.
#[must_use]
pub fn sniff_image_ext(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "png"
    } else if bytes.starts_with(b"\xFF\xD8\xFF") {
        "jpg"
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        "webp"
    } else if bytes.starts_with(b"II*\0") || bytes.starts_with(b"MM\0*") {
        "tiff"
    } else if bytes.starts_with(b"BM") {
        "bmp"
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        "gif"
    } else if bytes.len() >= 12
        && &bytes[4..8] == b"ftyp"
        && matches!(
            &bytes[8..12],
            b"heic" | b"heix" | b"hevc" | b"hevx" | b"mif1" | b"msf1"
        )
    {
        "heic"
    } else {
        "bin"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_images_pass_through_and_sniff_correctly() {
        let png = b"\x89PNG\r\n\x1a\nrest";
        let out = decode_if_zstd(png, 1024).unwrap();
        assert!(matches!(out, Cow::Borrowed(_)));
        assert_eq!(out.as_ref(), png);
        assert_eq!(sniff_image_ext(png), "png");

        assert_eq!(sniff_image_ext(b"\xFF\xD8\xFF\xE0data"), "jpg");
        assert_eq!(sniff_image_ext(b"RIFF\x00\x00\x00\x00WEBP"), "webp");
        assert_eq!(sniff_image_ext(b"II*\0data"), "tiff");
        assert_eq!(sniff_image_ext(b"MM\0*data"), "tiff");
        assert_eq!(sniff_image_ext(b"BMdata"), "bmp");
        assert_eq!(sniff_image_ext(b"GIF89adata"), "gif");
        assert_eq!(sniff_image_ext(b"\x00\x00\x00\x18ftypheic"), "heic");
        assert_eq!(sniff_image_ext(b"unknown"), "bin");
    }

    #[test]
    fn zstd_wrapped_png_decompresses_and_enforces_cap() {
        let raw = [b"\x89PNG\r\n\x1a\n".as_slice(), &vec![0x42; 512]].concat();
        let compressed = zstd::bulk::compress(&raw, 3).unwrap();
        assert!(is_zstd(&compressed));

        let restored = decode_if_zstd(&compressed, 1024).unwrap();
        assert_eq!(restored.as_ref(), raw.as_slice());
        assert_eq!(sniff_image_ext(&restored), "png");

        let err = decode_if_zstd(&compressed, 100).unwrap_err();
        assert!(err.to_string().contains("100 byte limit"), "{err}");
    }

    #[test]
    fn corrupt_zstd_fails_loudly() {
        let bad = [ZSTD_MAGIC.as_slice(), b"not-a-valid-frame"].concat();
        assert!(decode_if_zstd(&bad, 1024).is_err());
    }
}
