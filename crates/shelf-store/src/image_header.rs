//! Header-only image dimension parsing and streaming pure-Rust PNG downscaling.
//!
//! Avoids decoding multi-megapixel pasteboard bitmaps when only dimensions or a small card
//! thumbnail are needed.

use std::sync::OnceLock;

use image::{DynamicImage, ImageBuffer};

/// Parses `(width, height)` from the leading header bytes of PNG, JPEG, WebP, GIF, BMP, or TIFF
/// without decoding pixel data.
pub(crate) fn parse_image_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        parse_png_dims(bytes)
    } else if bytes.starts_with(&[0xFF, 0xD8]) {
        parse_jpeg_dims(bytes)
    } else if bytes.len() >= 16 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        parse_webp_dims(bytes)
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        parse_gif_dims(bytes)
    } else if bytes.starts_with(b"BM") {
        parse_bmp_dims(bytes)
    } else if bytes.len() >= 8 && (&bytes[..4] == b"II*\0" || &bytes[..4] == b"MM\0*") {
        parse_tiff_dims(bytes)
    } else {
        None
    }
}

fn parse_png_dims(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let width = read_u32_be(bytes, 16)?;
    let height = read_u32_be(bytes, 20)?;
    (width > 0 && height > 0).then_some((width, height))
}

fn parse_jpeg_dims(bytes: &[u8]) -> Option<(u32, u32)> {
    let mut pos = 2usize;
    while pos < bytes.len() {
        // Find marker prefix.
        if bytes[pos] != 0xFF {
            return None;
        }
        while pos < bytes.len() && bytes[pos] == 0xFF {
            pos += 1;
        }
        let marker = *bytes.get(pos)?;
        pos += 1;
        // EOI, SOS, or stuffed byte: stop before entropy-coded scan data.
        if marker == 0xD9 || marker == 0xDA || marker == 0x00 {
            return None;
        }
        // Standalone markers with no length field.
        if marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            continue;
        }
        let seg_len = usize::from(read_u16_be(bytes, pos)?);
        if seg_len < 2 {
            return None;
        }
        if matches!(marker, 0xC0..=0xC2) {
            if seg_len < 7 {
                return None;
            }
            let height = u32::from(read_u16_be(bytes, pos.checked_add(3)?)?);
            let width = u32::from(read_u16_be(bytes, pos.checked_add(5)?)?);
            return (width > 0 && height > 0).then_some((width, height));
        }
        pos = pos.checked_add(seg_len)?;
    }
    None
}

fn parse_webp_dims(bytes: &[u8]) -> Option<(u32, u32)> {
    match &bytes[12..16] {
        b"VP8 " => {
            if bytes.len() < 30 || bytes[23..26] != [0x9D, 0x01, 0x2A] {
                return None;
            }
            let width = u32::from(read_u16_le(bytes, 26)? & 0x3FFF);
            let height = u32::from(read_u16_le(bytes, 28)? & 0x3FFF);
            (width > 0 && height > 0).then_some((width, height))
        }
        b"VP8L" => {
            if bytes.len() < 25 || bytes[20] != 0x2F {
                return None;
            }
            let bits = read_u32_le(bytes, 21)?;
            let width = (bits & 0x3FFF) + 1;
            let height = ((bits >> 14) & 0x3FFF) + 1;
            Some((width, height))
        }
        b"VP8X" => {
            if bytes.len() < 30 {
                return None;
            }
            let width = 1 + u32::from_le_bytes([bytes[24], bytes[25], bytes[26], 0]);
            let height = 1 + u32::from_le_bytes([bytes[27], bytes[28], bytes[29], 0]);
            Some((width, height))
        }
        _ => None,
    }
}

fn parse_gif_dims(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 10 {
        return None;
    }
    let width = u32::from(read_u16_le(bytes, 6)?);
    let height = u32::from(read_u16_le(bytes, 8)?);
    (width > 0 && height > 0).then_some((width, height))
}

fn parse_bmp_dims(bytes: &[u8]) -> Option<(u32, u32)> {
    let dib_size = read_u32_le(bytes, 14)?;
    if dib_size == 12 {
        let width = u32::from(read_u16_le(bytes, 18)?);
        let height = u32::from(read_u16_le(bytes, 20)?);
        (width > 0 && height > 0).then_some((width, height))
    } else if dib_size >= 40 {
        let width = i32::from_le_bytes(bytes.get(18..22)?.try_into().ok()?);
        let height = i32::from_le_bytes(bytes.get(22..26)?.try_into().ok()?);
        if width <= 0 || height == 0 {
            return None;
        }
        Some((width.cast_unsigned(), height.unsigned_abs()))
    } else {
        None
    }
}

fn parse_tiff_dims(bytes: &[u8]) -> Option<(u32, u32)> {
    let le = &bytes[..4] == b"II*\0";
    let ifd_offset = usize::try_from(read_u32(bytes, 4, le)?).ok()?;
    let entry_count = usize::from(read_u16(bytes, ifd_offset, le)?).min(256);
    let mut width = None;
    let mut height = None;
    for i in 0..entry_count {
        let entry = ifd_offset.checked_add(2)?.checked_add(i.checked_mul(12)?)?;
        let tag = read_u16(bytes, entry, le)?;
        if tag != 256 && tag != 257 {
            continue;
        }
        let field_type = read_u16(bytes, entry.checked_add(2)?, le)?;
        let count = read_u32(bytes, entry.checked_add(4)?, le)?;
        if count != 1 {
            continue;
        }
        let value = match field_type {
            // In TIFF 6.0, a single SHORT value is left-justified in the 4-byte value field
            // for both little-endian and big-endian encodings.
            3 => u32::from(read_u16(bytes, entry.checked_add(8)?, le)?),
            4 => read_u32(bytes, entry.checked_add(8)?, le)?,
            _ => continue,
        };
        if tag == 256 {
            width = Some(value);
        } else {
            height = Some(value);
        }
        if let (Some(w), Some(h)) = (width, height) {
            return (w > 0 && h > 0).then_some((w, h));
        }
    }
    None
}

fn read_u16_be(bytes: &[u8], off: usize) -> Option<u16> {
    let slice = bytes.get(off..off.checked_add(2)?)?;
    Some(u16::from_be_bytes([slice[0], slice[1]]))
}

fn read_u16_le(bytes: &[u8], off: usize) -> Option<u16> {
    let slice = bytes.get(off..off.checked_add(2)?)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_be(bytes: &[u8], off: usize) -> Option<u32> {
    let slice = bytes.get(off..off.checked_add(4)?)?;
    Some(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_u32_le(bytes: &[u8], off: usize) -> Option<u32> {
    let slice = bytes.get(off..off.checked_add(4)?)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_u16(bytes: &[u8], off: usize, le: bool) -> Option<u16> {
    if le {
        read_u16_le(bytes, off)
    } else {
        read_u16_be(bytes, off)
    }
}

fn read_u32(bytes: &[u8], off: usize, le: bool) -> Option<u32> {
    if le {
        read_u32_le(bytes, off)
    } else {
        read_u32_be(bytes, off)
    }
}

// ---------------------------------------------------------------------------
// Streaming pure-Rust PNG row-by-row downscaler
// ---------------------------------------------------------------------------

const WIN_SIZE: usize = 32_768;
const WIN_MASK: usize = WIN_SIZE - 1;
const PRIMARY_BITS: u32 = 10;
const PRIMARY_SIZE: usize = 1 << PRIMARY_BITS;
const MAX_CODE_BITS: usize = 15;
const LINK_FLAG: u32 = 0x8000_0000;
const MAX_PNG_DIM: u32 = 65_536;

const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];
const CL_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

/// Decodes and downscales a non-interlaced 8-bit PNG row-by-row with a streaming separable
/// Triangle resampler so peak RAM stays in the low hundreds of KiB even for Retina screenshots.
///
/// Returns `None` when the PNG already fits within `edge` (letting callers keep bit-identical
/// output via `image::load_from_memory`) or when the format is unsupported or corrupt.
pub(crate) fn stream_downscale_png(raw: &[u8], edge: u32) -> Option<(DynamicImage, u32, u32)> {
    if edge == 0
        || raw.len() < 33
        || !raw.starts_with(b"\x89PNG\r\n\x1a\n")
        || raw[8..12] != [0, 0, 0, 13]
        || &raw[12..16] != b"IHDR"
    {
        return None;
    }

    let width = read_u32_be(raw, 16)?;
    let height = read_u32_be(raw, 20)?;
    if width == 0 || height == 0 || width > MAX_PNG_DIM || height > MAX_PNG_DIM {
        return None;
    }
    if width <= edge && height <= edge {
        return None;
    }

    let bit_depth = raw[24];
    let color_type = raw[25];
    let compression = raw[26];
    let filter_method = raw[27];
    let interlace = raw[28];
    if bit_depth != 8 || compression != 0 || filter_method != 0 || interlace != 0 {
        return None;
    }
    let bpp = match color_type {
        0 => 1usize,
        2 => 3,
        4 => 2,
        6 => 4,
        _ => return None,
    };

    let mut idat_chunks: Vec<&[u8]> = Vec::with_capacity(4);
    let mut pos = 33usize;
    let mut saw_iend = false;
    while pos.checked_add(12)? <= raw.len() {
        let len = usize::try_from(read_u32_be(raw, pos)?).ok()?;
        let kind = &raw[pos + 4..pos + 8];
        let data_start = pos + 8;
        let data_end = data_start.checked_add(len)?;
        let chunk_end = data_end.checked_add(4)?;
        if chunk_end > raw.len() {
            return None;
        }
        match kind {
            b"IDAT" => idat_chunks.push(&raw[data_start..data_end]),
            b"IEND" => {
                saw_iend = true;
                break;
            }
            // Fall back to `image` when a transparency chunk modifies RGB/Gray pixels.
            b"tRNS" => return None,
            _ => {}
        }
        pos = chunk_end;
    }
    if !saw_iend || idat_chunks.is_empty() {
        return None;
    }

    let longest = width.max(height);
    let fit = |side: u32| {
        let scaled = f64::from(side) * f64::from(edge) / f64::from(longest);
        (scaled.round() as u32).max(1)
    };
    let dst_w = fit(width);
    let dst_h = fit(height);
    // Match `blobs::shrink`: block-average down to at least 2x the target edge before Triangle.
    // Cap at 256 so `block * block * 255` stays well within `u32` even for tiny `edge`.
    let block = (longest / (2 * edge)).min(256) as usize;

    let mut sink = PngRowSink::new(width, height, bpp, dst_w, dst_h, block)?;
    inflate_zlib(&idat_chunks, &mut sink)?;
    let out = sink.finish()?;

    // Emit RGB8 directly as RGBA8 so `image-webp` encodes `&[u8]` without an expanding collect.
    let image = match bpp {
        1 => DynamicImage::ImageLuma8(ImageBuffer::from_raw(dst_w, dst_h, out)?),
        2 => DynamicImage::ImageLumaA8(ImageBuffer::from_raw(dst_w, dst_h, out)?),
        3 | 4 => DynamicImage::ImageRgba8(ImageBuffer::from_raw(dst_w, dst_h, out)?),
        _ => return None,
    };
    Some((image, width, height))
}

struct IdatBits<'a> {
    chunks: &'a [&'a [u8]],
    chunk_idx: usize,
    cur: &'a [u8],
    bit_buf: u64,
    bits_in_buf: u32,
}

impl<'a> IdatBits<'a> {
    const fn new(chunks: &'a [&'a [u8]]) -> Self {
        Self {
            chunks,
            chunk_idx: 0,
            cur: &[],
            bit_buf: 0,
            bits_in_buf: 0,
        }
    }

    #[inline(always)]
    fn refill(&mut self) {
        if self.bits_in_buf < 32 {
            if self.cur.len() >= 4 {
                let word = u32::from_le_bytes([self.cur[0], self.cur[1], self.cur[2], self.cur[3]]);
                self.bit_buf |= u64::from(word) << self.bits_in_buf;
                self.bits_in_buf += 32;
                self.cur = &self.cur[4..];
            } else {
                self.refill_slow();
            }
        }
    }

    #[cold]
    fn refill_slow(&mut self) {
        while self.bits_in_buf <= 56 {
            while self.cur.is_empty() {
                if self.chunk_idx >= self.chunks.len() {
                    return;
                }
                self.cur = self.chunks[self.chunk_idx];
                self.chunk_idx += 1;
            }
            if self.bits_in_buf < 32 && self.cur.len() >= 4 {
                let word = u32::from_le_bytes([self.cur[0], self.cur[1], self.cur[2], self.cur[3]]);
                self.bit_buf |= u64::from(word) << self.bits_in_buf;
                self.bits_in_buf += 32;
                self.cur = &self.cur[4..];
            } else {
                self.bit_buf |= u64::from(self.cur[0]) << self.bits_in_buf;
                self.bits_in_buf += 8;
                self.cur = &self.cur[1..];
            }
        }
    }

    #[inline(always)]
    fn read_bits(&mut self, n: u32) -> Option<u32> {
        if self.bits_in_buf < n {
            self.refill();
            if self.bits_in_buf < n {
                return None;
            }
        }
        let val = (self.bit_buf & ((1u64 << n) - 1)) as u32;
        self.bit_buf >>= n;
        self.bits_in_buf -= n;
        Some(val)
    }

    #[inline]
    fn align_to_byte(&mut self) {
        let rem = self.bits_in_buf & 7;
        if rem != 0 {
            self.bit_buf >>= rem;
            self.bits_in_buf -= rem;
        }
    }

    fn read_aligned_bytes(&mut self, mut dst: &mut [u8]) -> Option<()> {
        while !dst.is_empty() && self.bits_in_buf >= 8 {
            dst[0] = (self.bit_buf & 0xFF) as u8;
            self.bit_buf >>= 8;
            self.bits_in_buf -= 8;
            dst = &mut dst[1..];
        }
        while !dst.is_empty() {
            while self.cur.is_empty() {
                let next = *self.chunks.get(self.chunk_idx)?;
                self.cur = next;
                self.chunk_idx += 1;
            }
            let take = dst.len().min(self.cur.len());
            dst[..take].copy_from_slice(&self.cur[..take]);
            self.cur = &self.cur[take..];
            dst = &mut dst[take..];
        }
        Some(())
    }
}

struct HuffBuildScratch {
    sub_bits_needed: Vec<u8>,
    bucket_offsets: Vec<usize>,
    long_codes: Vec<(u32, u8, usize)>,
}

impl HuffBuildScratch {
    fn new() -> Self {
        Self {
            sub_bits_needed: Vec::new(),
            bucket_offsets: Vec::new(),
            long_codes: Vec::new(),
        }
    }
}

struct HuffScratch {
    cl_table: HuffTable,
    litlen_table: HuffTable,
    dist_table: HuffTable,
    all_lens: Vec<u8>,
    build: HuffBuildScratch,
}

impl HuffScratch {
    fn new() -> Self {
        Self {
            cl_table: HuffTable::empty(),
            litlen_table: HuffTable::empty(),
            dist_table: HuffTable::empty(),
            all_lens: Vec::with_capacity(286 + 30),
            build: HuffBuildScratch::new(),
        }
    }
}

struct HuffTable {
    primary: Vec<u32>,
    extra: Vec<u32>,
}

impl HuffTable {
    const fn empty() -> Self {
        Self {
            primary: Vec::new(),
            extra: Vec::new(),
        }
    }

    fn build(lengths: &[u8], allow_empty: bool) -> Option<Self> {
        let mut table = Self::empty();
        let mut scratch = HuffBuildScratch::new();
        table.build_into(lengths, allow_empty, &mut scratch)?;
        Some(table)
    }

    fn build_into(
        &mut self,
        lengths: &[u8],
        allow_empty: bool,
        scratch: &mut HuffBuildScratch,
    ) -> Option<()> {
        let mut bl_count = [0u32; MAX_CODE_BITS + 1];
        let mut max_bits = 0usize;
        for &len in lengths {
            let len = usize::from(len);
            if len > MAX_CODE_BITS {
                return None;
            }
            if len > 0 {
                bl_count[len] += 1;
                if len > max_bits {
                    max_bits = len;
                }
            }
        }
        self.primary.resize(PRIMARY_SIZE, 0);
        self.primary.fill(0);
        self.extra.clear();

        if max_bits == 0 {
            return allow_empty.then_some(());
        }
        // Reject oversubscribed Huffman trees.
        let mut left: i32 = 1;
        for &count in &bl_count[1..=max_bits] {
            left = left
                .checked_mul(2)?
                .checked_sub(i32::try_from(count).ok()?)?;
            if left < 0 {
                return None;
            }
        }

        let mut next_code = [0u32; MAX_CODE_BITS + 1];
        let mut code = 0u32;
        for bits in 1..=max_bits {
            code = (code + bl_count[bits - 1]) << 1;
            next_code[bits] = code;
        }

        let needs_extra = max_bits > PRIMARY_BITS as usize;
        if needs_extra {
            scratch.sub_bits_needed.resize(PRIMARY_SIZE, 0);
            scratch.sub_bits_needed.fill(0);
        }
        scratch.long_codes.clear();

        for (sym, &len) in lengths.iter().enumerate() {
            if len == 0 {
                continue;
            }
            let len_u32 = u32::from(len);
            let c = next_code[usize::from(len)];
            next_code[usize::from(len)] += 1;
            let rev = reverse_bits(c, len_u32);
            if len_u32 <= PRIMARY_BITS {
                let entry = ((sym as u32) << 4) | len_u32;
                let step = 1usize << len_u32;
                let mut idx = rev;
                while idx < PRIMARY_SIZE {
                    self.primary[idx] = entry;
                    idx += step;
                }
            } else {
                let bucket = rev & (PRIMARY_SIZE - 1);
                let extra_bits = len - PRIMARY_BITS as u8;
                if extra_bits > scratch.sub_bits_needed[bucket] {
                    scratch.sub_bits_needed[bucket] = extra_bits;
                }
                scratch.long_codes.push((sym as u32, len, rev));
            }
        }

        if !scratch.long_codes.is_empty() {
            scratch.bucket_offsets.resize(PRIMARY_SIZE, 0);
            let mut total_extra = 0usize;
            for (bucket, &sb) in scratch.sub_bits_needed.iter().enumerate() {
                if sb > 0 {
                    scratch.bucket_offsets[bucket] = total_extra;
                    self.primary[bucket] = LINK_FLAG | ((total_extra as u32) << 4) | u32::from(sb);
                    total_extra += 1usize << sb;
                }
            }
            self.extra.resize(total_extra, 0);
            for &(sym, len, rev) in &scratch.long_codes {
                let bucket = rev & (PRIMARY_SIZE - 1);
                let sb = u32::from(scratch.sub_bits_needed[bucket]);
                let rem_len = u32::from(len) - PRIMARY_BITS;
                let entry = (sym << 4) | rem_len;
                let offset = scratch.bucket_offsets[bucket];
                let step = 1usize << rem_len;
                let sub_size = 1usize << sb;
                let mut idx = rev >> PRIMARY_BITS;
                while idx < sub_size {
                    self.extra[offset + idx] = entry;
                    idx += step;
                }
            }
        }

        Some(())
    }

    #[inline(always)]
    fn decode(&self, bits: &mut IdatBits<'_>) -> Option<u32> {
        if bits.bits_in_buf < 16 {
            bits.refill();
        }
        let idx = (bits.bit_buf & (PRIMARY_SIZE as u64 - 1)) as usize;
        let entry = self.primary[idx];
        if entry == 0 {
            return None;
        }
        if (entry & LINK_FLAG) == 0 {
            let len = entry & 0xF;
            if bits.bits_in_buf < len {
                return None;
            }
            bits.bit_buf >>= len;
            bits.bits_in_buf -= len;
            return Some(entry >> 4);
        }
        let sub_bits = entry & 0xF;
        let sub_offset = ((entry & !LINK_FLAG) >> 4) as usize;
        if bits.bits_in_buf < PRIMARY_BITS {
            return None;
        }
        bits.bit_buf >>= PRIMARY_BITS;
        bits.bits_in_buf -= PRIMARY_BITS;
        if bits.bits_in_buf < sub_bits {
            bits.refill();
        }
        let sub_idx = (bits.bit_buf & ((1u64 << sub_bits) - 1)) as usize;
        let sub_entry = self.extra[sub_offset + sub_idx];
        if sub_entry == 0 {
            return None;
        }
        let rem_len = sub_entry & 0xF;
        if bits.bits_in_buf < rem_len {
            return None;
        }
        bits.bit_buf >>= rem_len;
        bits.bits_in_buf -= rem_len;
        Some(sub_entry >> 4)
    }
}

#[inline]
const fn reverse_bits(code: u32, len: u32) -> usize {
    (code.reverse_bits() >> (32 - len)) as usize
}

fn fixed_tables() -> Option<&'static (HuffTable, HuffTable)> {
    static FIXED: OnceLock<Option<(HuffTable, HuffTable)>> = OnceLock::new();
    FIXED
        .get_or_init(|| {
            let mut litlen = [0u8; 288];
            litlen[..=143].fill(8);
            litlen[144..=255].fill(9);
            litlen[256..=279].fill(7);
            litlen[280..=287].fill(8);
            let dist = [5u8; 32];
            Some((
                HuffTable::build(&litlen, false)?,
                HuffTable::build(&dist, false)?,
            ))
        })
        .as_ref()
}

fn build_dynamic_tables(bits: &mut IdatBits<'_>, scratch: &mut HuffScratch) -> Option<()> {
    let hlit = bits.read_bits(5)? as usize + 257;
    let hdist = bits.read_bits(5)? as usize + 1;
    let hclen = bits.read_bits(4)? as usize + 4;
    if hlit > 286 || hdist > 30 {
        return None;
    }

    let mut cl_lens = [0u8; 19];
    for &idx in &CL_ORDER[..hclen] {
        cl_lens[idx] = bits.read_bits(3)? as u8;
    }
    scratch
        .cl_table
        .build_into(&cl_lens, false, &mut scratch.build)?;

    let total = hlit + hdist;
    scratch.all_lens.clear();
    while scratch.all_lens.len() < total {
        let sym = scratch.cl_table.decode(bits)?;
        match sym {
            0..=15 => scratch.all_lens.push(sym as u8),
            16 => {
                let prev = *scratch.all_lens.last()?;
                let repeat = bits.read_bits(2)? as usize + 3;
                if scratch.all_lens.len() + repeat > total {
                    return None;
                }
                scratch
                    .all_lens
                    .resize(scratch.all_lens.len() + repeat, prev);
            }
            17 => {
                let repeat = bits.read_bits(3)? as usize + 3;
                if scratch.all_lens.len() + repeat > total {
                    return None;
                }
                scratch.all_lens.resize(scratch.all_lens.len() + repeat, 0);
            }
            18 => {
                let repeat = bits.read_bits(7)? as usize + 11;
                if scratch.all_lens.len() + repeat > total {
                    return None;
                }
                scratch.all_lens.resize(scratch.all_lens.len() + repeat, 0);
            }
            _ => return None,
        }
    }

    scratch
        .litlen_table
        .build_into(&scratch.all_lens[..hlit], false, &mut scratch.build)?;
    scratch
        .dist_table
        .build_into(&scratch.all_lens[hlit..], true, &mut scratch.build)?;
    Some(())
}

fn inflate_zlib(chunks: &[&[u8]], sink: &mut PngRowSink) -> Option<()> {
    let mut bits = IdatBits::new(chunks);
    let mut header = [0u8; 2];
    bits.read_aligned_bytes(&mut header)?;
    let [cmf, flg] = header;
    if (cmf & 0x0F) != 8
        || (cmf >> 4) > 7
        || (flg & 0x20) != 0
        || !(u16::from(cmf) * 256 + u16::from(flg)).is_multiple_of(31)
    {
        return None;
    }

    let mut window = vec![0u8; WIN_SIZE];
    let mut win_pos = 0usize;
    let mut seen_out = 0usize;
    let mut huff_scratch: Option<HuffScratch> = None;

    loop {
        let bfinal = bits.read_bits(1)?;
        let btype = bits.read_bits(2)?;
        match btype {
            0 => {
                bits.align_to_byte();
                let mut lens = [0u8; 4];
                bits.read_aligned_bytes(&mut lens)?;
                let len = u16::from_le_bytes([lens[0], lens[1]]);
                let nlen = u16::from_le_bytes([lens[2], lens[3]]);
                if len != !nlen {
                    return None;
                }
                let mut rem = usize::from(len);
                while rem > 0 {
                    if sink.rows_seen >= sink.height {
                        return None;
                    }
                    let take = rem.min(sink.free_in_row());
                    let start = sink.row_fill;
                    bits.read_aligned_bytes(&mut sink.raw_row[start..start + take])?;
                    copy_into_window(
                        &mut window,
                        &mut win_pos,
                        &sink.raw_row[start..start + take],
                    );
                    seen_out = seen_out.saturating_add(take).min(WIN_SIZE);
                    sink.advance(take)?;
                    rem -= take;
                }
            }
            1 => {
                let (litlen, dist) = fixed_tables()?;
                inflate_huffman_block(
                    &mut bits,
                    litlen,
                    dist,
                    &mut window,
                    &mut win_pos,
                    &mut seen_out,
                    sink,
                )?;
            }
            2 => {
                let scratch = huff_scratch.get_or_insert_with(HuffScratch::new);
                build_dynamic_tables(&mut bits, scratch)?;
                inflate_huffman_block(
                    &mut bits,
                    &scratch.litlen_table,
                    &scratch.dist_table,
                    &mut window,
                    &mut win_pos,
                    &mut seen_out,
                    sink,
                )?;
            }
            _ => return None,
        }
        if bfinal == 1 {
            break;
        }
    }

    if sink.row_fill != 0 || sink.rows_seen != sink.height {
        return None;
    }

    bits.align_to_byte();
    let mut trailer = [0u8; 4];
    bits.read_aligned_bytes(&mut trailer)?;
    Some(())
}

fn inflate_huffman_block(
    bits: &mut IdatBits<'_>,
    litlen: &HuffTable,
    dist_table: &HuffTable,
    window: &mut [u8],
    win_pos_out: &mut usize,
    seen_out_ref: &mut usize,
    sink: &mut PngRowSink,
) -> Option<()> {
    let mut win_pos = *win_pos_out;
    let mut seen_out = *seen_out_ref;

    loop {
        let sym = litlen.decode(bits)?;
        if sym < 256 {
            let b = sym as u8;
            window[win_pos] = b;
            win_pos = (win_pos + 1) & WIN_MASK;
            if seen_out < WIN_SIZE {
                seen_out += 1;
            }
            sink.push_byte(b)?;
        } else if sym == 256 {
            *win_pos_out = win_pos;
            *seen_out_ref = seen_out;
            return Some(());
        } else if sym <= 285 {
            let len_idx = (sym - 257) as usize;
            let len_extra = u32::from(LEN_EXTRA[len_idx]);
            let match_len = usize::from(LEN_BASE[len_idx])
                + if len_extra > 0 {
                    bits.read_bits(len_extra)? as usize
                } else {
                    0
                };
            let dist_sym = dist_table.decode(bits)? as usize;
            if dist_sym >= 30 {
                return None;
            }
            let dist_extra = u32::from(DIST_EXTRA[dist_sym]);
            let dist = usize::from(DIST_BASE[dist_sym])
                + if dist_extra > 0 {
                    bits.read_bits(dist_extra)? as usize
                } else {
                    0
                };
            if dist == 0 || dist > seen_out || dist > WIN_SIZE {
                return None;
            }

            if dist == 1 {
                let b = window[(win_pos + WIN_SIZE - 1) & WIN_MASK];
                let first = (WIN_SIZE - win_pos).min(match_len);
                window[win_pos..win_pos + first].fill(b);
                sink.push_slice(&window[win_pos..win_pos + first])?;
                if first < match_len {
                    let rest = match_len - first;
                    window[..rest].fill(b);
                    sink.push_slice(&window[..rest])?;
                }
                win_pos = (win_pos + match_len) & WIN_MASK;
                seen_out = seen_out.saturating_add(match_len).min(WIN_SIZE);
                continue;
            }

            let src_start = (win_pos + WIN_SIZE - dist) & WIN_MASK;
            if dist >= match_len
                && src_start + match_len <= WIN_SIZE
                && win_pos + match_len <= WIN_SIZE
            {
                window.copy_within(src_start..src_start + match_len, win_pos);
                sink.push_slice(&window[win_pos..win_pos + match_len])?;
                win_pos = (win_pos + match_len) & WIN_MASK;
                if seen_out < WIN_SIZE {
                    seen_out = seen_out.saturating_add(match_len).min(WIN_SIZE);
                }
            } else {
                let mut rem = match_len;
                while rem > 0 {
                    if sink.rows_seen >= sink.height {
                        return None;
                    }
                    let take = rem.min(sink.free_in_row());
                    let row_start = sink.row_fill;
                    for dst in &mut sink.raw_row[row_start..row_start + take] {
                        let b = window[(win_pos + WIN_SIZE - dist) & WIN_MASK];
                        *dst = b;
                        window[win_pos] = b;
                        win_pos = (win_pos + 1) & WIN_MASK;
                    }
                    seen_out = seen_out.saturating_add(take).min(WIN_SIZE);
                    sink.advance(take)?;
                    rem -= take;
                }
            }
        } else {
            return None;
        }
    }
}

fn copy_into_window(window: &mut [u8], win_pos: &mut usize, data: &[u8]) {
    if data.len() >= WIN_SIZE {
        let tail = &data[data.len() - WIN_SIZE..];
        window.copy_from_slice(tail);
        *win_pos = 0;
        return;
    }
    let first = (WIN_SIZE - *win_pos).min(data.len());
    window[*win_pos..*win_pos + first].copy_from_slice(&data[..first]);
    if first < data.len() {
        let rest = data.len() - first;
        window[..rest].copy_from_slice(&data[first..]);
    }
    *win_pos = (*win_pos + data.len()) & WIN_MASK;
}

#[inline]
fn triangle(x: f32) -> f32 {
    let a = x.abs();
    if a < 1.0 { 1.0 - a } else { 0.0 }
}

#[inline]
fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let a = i32::from(a);
    let b = i32::from(b);
    let c = i32::from(c);
    let p = a + b - c;
    let pa = (p - a).abs();
    let pb = (p - b).abs();
    let pc = (p - c).abs();
    if pa <= pb && pa <= pc {
        a as u8
    } else if pb <= pc {
        b as u8
    } else {
        c as u8
    }
}

const WEIGHT_SHIFT: u32 = 14;
const WEIGHT_ONE: i32 = 1 << WEIGHT_SHIFT;
const H_SHIFT: u32 = 8;
const H_ROUND_HALF: u32 = 1 << (H_SHIFT - 1);
const V_SHIFT: u32 = 6 + WEIGHT_SHIFT;
const V_ROUND_HALF: u32 = 1 << (V_SHIFT - 1);

/// Normalizes positive floating-point filter taps into Q14 `u16` weights summing to `16_384`.
fn push_normalized_q14(raw: &[f32], sum: f32, out: &mut Vec<u16>) {
    let start = out.len();
    let mut q_sum = 0i32;
    let mut max_i = 0usize;
    let mut max_v = -1i32;
    for (i, &w) in raw.iter().enumerate() {
        let q = ((w / sum) * WEIGHT_ONE as f32).round() as i32;
        let q = q.clamp(0, WEIGHT_ONE);
        out.push(q as u16);
        q_sum += q;
        if q > max_v {
            max_v = q;
            max_i = i;
        }
    }
    let mut diff = WEIGHT_ONE - q_sum;
    if diff != 0 && !raw.is_empty() {
        let slot = &mut out[start + max_i];
        let adjusted = i32::from(*slot) + diff;
        if (0..=WEIGHT_ONE).contains(&adjusted) {
            *slot = adjusted as u16;
            diff = 0;
        }
        if diff != 0 {
            let step = if diff > 0 { 1i32 } else { -1i32 };
            while diff != 0 {
                let mut moved = false;
                for w in &mut out[start..] {
                    let next = i32::from(*w) + step;
                    if (0..=WEIGHT_ONE).contains(&next) {
                        *w = next as u16;
                        diff -= step;
                        moved = true;
                        if diff == 0 {
                            break;
                        }
                    }
                }
                if !moved {
                    break;
                }
            }
        }
    }
}

struct ActiveRow {
    dy: usize,
    y_start: usize,
    y_end: usize,
    w_offset: usize,
    accum: Vec<u32>,
}

struct Resampler {
    dst_w: usize,
    dst_h: usize,
    // Horizontal Q14 Triangle filter taps: (src_x_start, tap_len, weight_offset).
    h_taps: Vec<(usize, usize, usize)>,
    h_weights: Vec<u16>,
    // Horizontal output in Q6 fixed-point (`0..=16_320`).
    h_buf: Vec<u16>,
    // Vertical Q14 Triangle filter metadata per destination row: (y_start, y_end, weight_offset).
    v_rows: Vec<(usize, usize, usize)>,
    v_weights: Vec<u16>,
    next_dy: usize,
    active: Vec<ActiveRow>,
    free_accums: Vec<Vec<u32>>,
    out: Vec<u8>,
}

impl Resampler {
    fn new(src_w: usize, src_h: usize, bpp: usize, dst_w: usize, dst_h: usize) -> Option<Self> {
        let dst_row_elems = dst_w.checked_mul(bpp)?;
        let out_bpp = if bpp == 3 { 4 } else { bpp };
        let out_len = dst_w.checked_mul(out_bpp)?.checked_mul(dst_h)?;

        let ratio_x = src_w as f32 / dst_w as f32;
        let sratio_x = ratio_x.max(1.0);
        let max_h_taps = (2.0 * sratio_x).ceil() as usize + 1;
        let mut h_taps = Vec::with_capacity(dst_w);
        let mut h_weights = Vec::with_capacity(dst_w.checked_mul(max_h_taps)?);
        let mut raw_w = Vec::with_capacity(max_h_taps);

        for dx in 0..dst_w {
            let input_x = (dx as f32 + 0.5) * ratio_x;
            let left = ((input_x - sratio_x).floor() as i64).clamp(0, src_w as i64 - 1) as usize;
            let right =
                ((input_x + sratio_x).ceil() as i64).clamp(left as i64 + 1, src_w as i64) as usize;
            let center = input_x - 0.5;
            let w_offset = h_weights.len();
            raw_w.clear();
            let mut sum = 0.0f32;
            let mut first = None;
            let mut last = left;
            for sx in left..right {
                let w = triangle((sx as f32 - center) / sratio_x);
                if w > 0.0 {
                    if first.is_none() {
                        first = Some(sx);
                    }
                    last = sx;
                    raw_w.push(w);
                    sum += w;
                }
            }
            if let Some(start) = first
                && sum > 0.0
            {
                push_normalized_q14(&raw_w, sum, &mut h_weights);
                h_taps.push((start, last - start + 1, w_offset));
            } else {
                let nearest = (center.round() as i64).clamp(0, src_w as i64 - 1) as usize;
                h_weights.push(WEIGHT_ONE as u16);
                h_taps.push((nearest, 1, w_offset));
            }
        }

        let ratio_y = src_h as f32 / dst_h as f32;
        let sratio_y = ratio_y.max(1.0);
        let max_v_taps = (2.0 * sratio_y).ceil() as usize + 1;
        let mut v_rows = Vec::with_capacity(dst_h);
        let mut v_weights = Vec::with_capacity(dst_h.checked_mul(max_v_taps)?);
        raw_w.reserve(max_v_taps.saturating_sub(raw_w.capacity()));

        for dy in 0..dst_h {
            let input_y = (dy as f32 + 0.5) * ratio_y;
            let top = ((input_y - sratio_y).floor() as i64).clamp(0, src_h as i64 - 1) as usize;
            let bottom =
                ((input_y + sratio_y).ceil() as i64).clamp(top as i64 + 1, src_h as i64) as usize;
            let center = input_y - 0.5;
            let w_offset = v_weights.len();
            raw_w.clear();
            let mut sum = 0.0f32;
            let mut first = None;
            let mut last = top;
            for sy in top..bottom {
                let w = triangle((sy as f32 - center) / sratio_y);
                if w > 0.0 {
                    if first.is_none() {
                        first = Some(sy);
                    }
                    last = sy;
                    raw_w.push(w);
                    sum += w;
                }
            }
            if let Some(y_start) = first
                && sum > 0.0
            {
                push_normalized_q14(&raw_w, sum, &mut v_weights);
                v_rows.push((y_start, last, w_offset));
            } else {
                let nearest = (center.round() as i64).clamp(0, src_h as i64 - 1) as usize;
                v_weights.push(WEIGHT_ONE as u16);
                v_rows.push((nearest, nearest, w_offset));
            }
        }

        Some(Self {
            dst_w,
            dst_h,
            h_taps,
            h_weights,
            h_buf: vec![0u16; dst_row_elems],
            v_rows,
            v_weights,
            next_dy: 0,
            active: Vec::with_capacity(4),
            free_accums: Vec::with_capacity(4),
            out: vec![0u8; out_len],
        })
    }

    fn push_row<const CH: usize>(&mut self, sy: usize, src: &[u8]) {
        resample_h::<CH>(src, &self.h_taps, &self.h_weights, &mut self.h_buf);

        let row_elems = self.dst_w * CH;
        while self.next_dy < self.dst_h {
            let (y_start, y_end, w_offset) = self.v_rows[self.next_dy];
            if y_start > sy {
                break;
            }
            let mut accum = self
                .free_accums
                .pop()
                .unwrap_or_else(|| vec![0u32; row_elems]);
            accum.fill(0);
            self.active.push(ActiveRow {
                dy: self.next_dy,
                y_start,
                y_end,
                w_offset,
                accum,
            });
            self.next_dy += 1;
        }

        let mut i = 0;
        while i < self.active.len() {
            let row = &mut self.active[i];
            let wy = u32::from(self.v_weights[row.w_offset + (sy - row.y_start)]);
            if wy != 0 {
                for (acc, &hv) in row.accum.iter_mut().zip(&self.h_buf) {
                    *acc += u32::from(hv) * wy;
                }
            }
            if sy == row.y_end {
                let row = self.active.swap_remove(i);
                if CH == 3 {
                    let dst_start = row.dy * self.dst_w * 4;
                    let dst_row = &mut self.out[dst_start..dst_start + self.dst_w * 4];
                    let (src_px, _) = row.accum.as_chunks::<3>();
                    let (dst_px, _) = dst_row.as_chunks_mut::<4>();
                    for (d, s) in dst_px.iter_mut().zip(src_px) {
                        d[0] = ((s[0] + V_ROUND_HALF) >> V_SHIFT).min(255) as u8;
                        d[1] = ((s[1] + V_ROUND_HALF) >> V_SHIFT).min(255) as u8;
                        d[2] = ((s[2] + V_ROUND_HALF) >> V_SHIFT).min(255) as u8;
                        d[3] = 255;
                    }
                } else {
                    let dst_start = row.dy * row_elems;
                    for (d, &s) in self.out[dst_start..dst_start + row_elems]
                        .iter_mut()
                        .zip(&row.accum)
                    {
                        *d = ((s + V_ROUND_HALF) >> V_SHIFT).min(255) as u8;
                    }
                }
                self.free_accums.push(row.accum);
            } else {
                i += 1;
            }
        }
    }

    fn finish(self, expected_src_h: usize, src_rows_seen: usize) -> Option<Vec<u8>> {
        if src_rows_seen != expected_src_h || self.next_dy != self.dst_h || !self.active.is_empty()
        {
            return None;
        }
        Some(self.out)
    }
}

struct PngRowSink {
    width: usize,
    height: usize,
    bpp: usize,
    block: usize,
    src_h: usize,
    raw_row: Vec<u8>,
    row_fill: usize,
    rows_seen: usize,
    prev_row: Vec<u8>,
    curr_row: Vec<u8>,
    blk_sums: Vec<u32>,
    blk_row: Vec<u8>,
    blk_deep: usize,
    blk_rows_seen: usize,
    resampler: Resampler,
}

impl PngRowSink {
    fn new(
        width: u32,
        height: u32,
        bpp: usize,
        dst_w: u32,
        dst_h: u32,
        block: usize,
    ) -> Option<Self> {
        let width_usize = usize::try_from(width).ok()?;
        let height_usize = usize::try_from(height).ok()?;
        let row_bytes = width_usize.checked_mul(bpp)?;
        let stride = row_bytes.checked_add(1)?;
        let dst_w_usize = usize::try_from(dst_w).ok()?;
        let dst_h_usize = usize::try_from(dst_h).ok()?;

        let (src_w, src_h, blk_sums, blk_row) = if block >= 2 {
            let blk_w = width_usize.div_ceil(block);
            let blk_h = height_usize.div_ceil(block);
            let blk_elems = blk_w.checked_mul(bpp)?;
            (blk_w, blk_h, vec![0u32; blk_elems], vec![0u8; blk_elems])
        } else {
            (width_usize, height_usize, Vec::new(), Vec::new())
        };

        let resampler = Resampler::new(src_w, src_h, bpp, dst_w_usize, dst_h_usize)?;

        Some(Self {
            width: width_usize,
            height: height_usize,
            bpp,
            block,
            src_h,
            raw_row: vec![0u8; stride],
            row_fill: 0,
            rows_seen: 0,
            prev_row: vec![0u8; row_bytes],
            curr_row: vec![0u8; row_bytes],
            blk_sums,
            blk_row,
            blk_deep: 0,
            blk_rows_seen: 0,
            resampler,
        })
    }

    #[inline(always)]
    fn free_in_row(&self) -> usize {
        self.raw_row.len() - self.row_fill
    }

    #[inline(always)]
    fn push_byte(&mut self, b: u8) -> Option<()> {
        if self.rows_seen >= self.height {
            return None;
        }
        self.raw_row[self.row_fill] = b;
        self.row_fill += 1;
        if self.row_fill == self.raw_row.len() {
            self.flush_row()?;
        }
        Some(())
    }

    #[inline]
    fn push_slice(&mut self, mut data: &[u8]) -> Option<()> {
        while !data.is_empty() {
            if self.rows_seen >= self.height {
                return None;
            }
            let take = data.len().min(self.raw_row.len() - self.row_fill);
            self.raw_row[self.row_fill..self.row_fill + take].copy_from_slice(&data[..take]);
            self.row_fill += take;
            data = &data[take..];
            if self.row_fill == self.raw_row.len() {
                self.flush_row()?;
            }
        }
        Some(())
    }

    #[inline]
    fn advance(&mut self, n: usize) -> Option<()> {
        if self.rows_seen >= self.height {
            return None;
        }
        self.row_fill += n;
        if self.row_fill == self.raw_row.len() {
            self.flush_row()?;
        }
        Some(())
    }

    fn flush_row(&mut self) -> Option<()> {
        let sy = self.rows_seen;
        if sy >= self.height {
            return None;
        }
        self.row_fill = 0;

        let filter = self.raw_row[0];
        let row_bytes = self.curr_row.len();
        let src = &self.raw_row[1..1 + row_bytes];
        let prev = &self.prev_row[..row_bytes];
        let curr = &mut self.curr_row[..row_bytes];
        let is_last_row = sy + 1 == self.height;

        match self.bpp {
            1 => {
                unfilter_row::<1>(filter, src, prev, curr)?;
                self.process_unfiltered::<1>(sy, is_last_row);
            }
            2 => {
                unfilter_row::<2>(filter, src, prev, curr)?;
                self.process_unfiltered::<2>(sy, is_last_row);
            }
            3 => {
                unfilter_row::<3>(filter, src, prev, curr)?;
                self.process_unfiltered::<3>(sy, is_last_row);
            }
            4 => {
                unfilter_row::<4>(filter, src, prev, curr)?;
                self.process_unfiltered::<4>(sy, is_last_row);
            }
            _ => return None,
        }

        std::mem::swap(&mut self.prev_row, &mut self.curr_row);
        self.rows_seen += 1;
        Some(())
    }

    fn process_unfiltered<const CH: usize>(&mut self, sy: usize, is_last_row: bool) {
        if self.block >= 2 {
            accumulate_block_row::<CH>(&self.curr_row, &mut self.blk_sums, self.block);
            self.blk_deep += 1;
            if self.blk_deep == self.block || is_last_row {
                flush_block_row::<CH>(
                    &mut self.blk_sums,
                    &mut self.blk_row,
                    self.width,
                    self.block,
                    self.blk_deep,
                );
                let by = self.blk_rows_seen;
                self.blk_rows_seen += 1;
                self.blk_deep = 0;
                self.resampler.push_row::<CH>(by, &self.blk_row);
            }
        } else {
            self.resampler.push_row::<CH>(sy, &self.curr_row);
            self.blk_rows_seen += 1;
        }
    }

    fn finish(self) -> Option<Vec<u8>> {
        if self.rows_seen != self.height {
            return None;
        }
        self.resampler.finish(self.src_h, self.blk_rows_seen)
    }
}

fn unfilter_row<const CH: usize>(
    filter: u8,
    src: &[u8],
    prev: &[u8],
    curr: &mut [u8],
) -> Option<()> {
    match filter {
        0 => curr.copy_from_slice(src),
        1 => {
            let (src_px, _) = src.as_chunks::<CH>();
            let (curr_px, _) = curr.as_chunks_mut::<CH>();
            let mut left = [0u8; CH];
            for (dst, s) in curr_px.iter_mut().zip(src_px) {
                for c in 0..CH {
                    left[c] = s[c].wrapping_add(left[c]);
                }
                *dst = left;
            }
        }
        2 => {
            for ((dst, &s), &p) in curr.iter_mut().zip(src).zip(prev) {
                *dst = s.wrapping_add(p);
            }
        }
        3 => {
            let (src_px, _) = src.as_chunks::<CH>();
            let (prev_px, _) = prev.as_chunks::<CH>();
            let (curr_px, _) = curr.as_chunks_mut::<CH>();
            let mut left = [0u8; CH];
            for ((dst, s), p) in curr_px.iter_mut().zip(src_px).zip(prev_px) {
                for c in 0..CH {
                    let avg = ((u16::from(left[c]) + u16::from(p[c])) >> 1) as u8;
                    left[c] = s[c].wrapping_add(avg);
                }
                *dst = left;
            }
        }
        4 => {
            let (src_px, _) = src.as_chunks::<CH>();
            let (prev_px, _) = prev.as_chunks::<CH>();
            let (curr_px, _) = curr.as_chunks_mut::<CH>();
            let mut left = [0u8; CH];
            let mut upper_left = [0u8; CH];
            for ((dst, s), p) in curr_px.iter_mut().zip(src_px).zip(prev_px) {
                for c in 0..CH {
                    let pred = paeth(left[c], p[c], upper_left[c]);
                    let val = s[c].wrapping_add(pred);
                    upper_left[c] = p[c];
                    left[c] = val;
                }
                *dst = left;
            }
        }
        _ => return None,
    }
    Some(())
}

fn accumulate_block_row<const CH: usize>(src: &[u8], blk_sums: &mut [u32], block: usize) {
    let (dst_px, _) = blk_sums.as_chunks_mut::<CH>();
    let (src_px, _) = src.as_chunks::<CH>();
    for (sum, chunk) in dst_px.iter_mut().zip(src_px.chunks(block)) {
        for p in chunk {
            for c in 0..CH {
                sum[c] += u32::from(p[c]);
            }
        }
    }
}

fn flush_block_row<const CH: usize>(
    blk_sums: &mut [u32],
    blk_row: &mut [u8],
    width: usize,
    block: usize,
    deep: usize,
) {
    let (sums, _) = blk_sums.as_chunks_mut::<CH>();
    let (out, _) = blk_row.as_chunks_mut::<CH>();
    let full_blocks = width / block;
    let full_count = (block * deep) as u32;
    let full_half = full_count >> 1;
    // Exact multiply-shift reciprocal for `2 <= full_count <= 65_536` and `sum <= 255 * full_count`.
    let full_inv = ((1u64 << 40) + u64::from(full_count) - 1) / u64::from(full_count);
    for (sum, dst) in sums[..full_blocks].iter_mut().zip(&mut out[..full_blocks]) {
        for c in 0..CH {
            let num = u64::from(sum[c] + full_half);
            dst[c] = ((num * full_inv) >> 40) as u8;
            sum[c] = 0;
        }
    }
    if full_blocks < sums.len() {
        let across = width - full_blocks * block;
        let count = (across * deep) as u32;
        let half = count >> 1;
        let sum = &mut sums[full_blocks];
        let dst = &mut out[full_blocks];
        for c in 0..CH {
            dst[c] = ((sum[c] + half) / count) as u8;
            sum[c] = 0;
        }
    }
}

fn resample_h<const CH: usize>(
    src: &[u8],
    taps: &[(usize, usize, usize)],
    weights: &[u16],
    dst: &mut [u16],
) {
    let (dst_px, _) = dst.as_chunks_mut::<CH>();
    for (out_px, &(x_start, len, w_offset)) in dst_px.iter_mut().zip(taps) {
        let mut acc = [0u32; CH];
        let src_start = x_start * CH;
        let ws = &weights[w_offset..w_offset + len];
        let pixels = &src[src_start..src_start + len * CH];
        for (pixel, &w) in pixels.as_chunks::<CH>().0.iter().zip(ws) {
            let w = u32::from(w);
            for c in 0..CH {
                acc[c] += u32::from(pixel[c]) * w;
            }
        }
        for c in 0..CH {
            out_px[c] = ((acc[c] + H_ROUND_HALF) >> H_SHIFT) as u16;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use image::codecs::png::{CompressionType, FilterType as PngFilter, PngEncoder};
    use image::imageops::FilterType;
    use image::{ImageEncoder, Luma, Rgb, Rgba};

    use super::*;

    fn encode_png_with(
        img: &DynamicImage,
        compression: CompressionType,
        filter: PngFilter,
    ) -> Vec<u8> {
        let mut buf = Vec::new();
        let encoder = PngEncoder::new_with_quality(&mut buf, compression, filter);
        encoder
            .write_image(
                img.as_bytes(),
                img.width(),
                img.height(),
                img.color().into(),
            )
            .unwrap();
        buf
    }

    /// Re-chunks a valid PNG's `IDAT` payload into multiple small `IDAT` chunks.
    fn split_idat_chunks(png: &[u8], chunk_size: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(png.len() + 256);
        out.extend_from_slice(&png[..8]);
        let mut idat = Vec::new();
        let mut after_idat = Vec::new();
        let mut pos = 8usize;
        while pos + 12 <= png.len() {
            let len = u32::from_be_bytes(png[pos..pos + 4].try_into().unwrap()) as usize;
            let kind = &png[pos + 4..pos + 8];
            let end = pos + 12 + len;
            match kind {
                b"IHDR" => out.extend_from_slice(&png[pos..end]),
                b"IDAT" => idat.extend_from_slice(&png[pos + 8..pos + 8 + len]),
                _ => after_idat.extend_from_slice(&png[pos..end]),
            }
            pos = end;
        }
        for part in idat.chunks(chunk_size) {
            out.extend_from_slice(&(part.len() as u32).to_be_bytes());
            out.extend_from_slice(b"IDAT");
            out.extend_from_slice(part);
            // Stream downscaler validates zlib Adler-32 rather than chunk CRC.
            out.extend_from_slice(&[0, 0, 0, 0]);
        }
        out.extend_from_slice(&after_idat);
        out
    }

    #[test]
    fn parses_header_dimensions_across_formats() {
        // PNG
        let mut png = Vec::new();
        let img = DynamicImage::ImageRgb8(ImageBuffer::from_pixel(321, 123, Rgb([1, 2, 3])));
        img.write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        assert_eq!(parse_image_dimensions(&png), Some((321, 123)));

        // JPEG
        let mut jpg = Vec::new();
        img.write_to(&mut Cursor::new(&mut jpg), image::ImageFormat::Jpeg)
            .unwrap();
        assert_eq!(parse_image_dimensions(&jpg), Some((321, 123)));

        // GIF
        let mut gif = Vec::new();
        img.write_to(&mut Cursor::new(&mut gif), image::ImageFormat::Gif)
            .unwrap();
        assert_eq!(parse_image_dimensions(&gif), Some((321, 123)));

        // BMP (bottom-up and synthetic negative top-down height)
        let mut bmp = Vec::new();
        img.write_to(&mut Cursor::new(&mut bmp), image::ImageFormat::Bmp)
            .unwrap();
        assert_eq!(parse_image_dimensions(&bmp), Some((321, 123)));
        bmp[22..26].copy_from_slice(&(-123i32).to_le_bytes());
        assert_eq!(parse_image_dimensions(&bmp), Some((321, 123)));

        // WebP VP8X / VP8 / VP8L synthetic headers
        let mut vp8x = [0u8; 30];
        vp8x[..4].copy_from_slice(b"RIFF");
        vp8x[8..16].copy_from_slice(b"WEBPVP8X");
        let (w_m1, h_m1) = (1919u32, 1079u32);
        vp8x[24..27].copy_from_slice(&w_m1.to_le_bytes()[..3]);
        vp8x[27..30].copy_from_slice(&h_m1.to_le_bytes()[..3]);
        assert_eq!(parse_image_dimensions(&vp8x), Some((1920, 1080)));

        let mut vp8 = [0u8; 30];
        vp8[..4].copy_from_slice(b"RIFF");
        vp8[8..16].copy_from_slice(b"WEBPVP8 ");
        vp8[23..26].copy_from_slice(&[0x9D, 0x01, 0x2A]);
        vp8[26..28].copy_from_slice(&640u16.to_le_bytes());
        vp8[28..30].copy_from_slice(&480u16.to_le_bytes());
        assert_eq!(parse_image_dimensions(&vp8), Some((640, 480)));

        let mut vp8l = [0u8; 25];
        vp8l[..4].copy_from_slice(b"RIFF");
        vp8l[8..16].copy_from_slice(b"WEBPVP8L");
        vp8l[20] = 0x2F;
        let packed = (800u32 - 1) | ((600u32 - 1) << 14);
        vp8l[21..25].copy_from_slice(&packed.to_le_bytes());
        assert_eq!(parse_image_dimensions(&vp8l), Some((800, 600)));

        // TIFF little-endian (SHORT width, LONG height)
        let mut tiff_le = vec![0u8; 34];
        tiff_le[..4].copy_from_slice(b"II*\0");
        tiff_le[4..8].copy_from_slice(&8u32.to_le_bytes());
        tiff_le[8..10].copy_from_slice(&2u16.to_le_bytes());
        tiff_le[10..12].copy_from_slice(&256u16.to_le_bytes());
        tiff_le[12..14].copy_from_slice(&3u16.to_le_bytes());
        tiff_le[14..18].copy_from_slice(&1u32.to_le_bytes());
        tiff_le[18..20].copy_from_slice(&1024u16.to_le_bytes());
        tiff_le[22..24].copy_from_slice(&257u16.to_le_bytes());
        tiff_le[24..26].copy_from_slice(&4u16.to_le_bytes());
        tiff_le[26..30].copy_from_slice(&1u32.to_le_bytes());
        tiff_le[30..34].copy_from_slice(&768u32.to_le_bytes());
        assert_eq!(parse_image_dimensions(&tiff_le), Some((1024, 768)));

        // TIFF big-endian (SHORT width left-justified, LONG height)
        let mut tiff_be = vec![0u8; 34];
        tiff_be[..4].copy_from_slice(b"MM\0*");
        tiff_be[4..8].copy_from_slice(&8u32.to_be_bytes());
        tiff_be[8..10].copy_from_slice(&2u16.to_be_bytes());
        tiff_be[10..12].copy_from_slice(&256u16.to_be_bytes());
        tiff_be[12..14].copy_from_slice(&3u16.to_be_bytes());
        tiff_be[14..18].copy_from_slice(&1u32.to_be_bytes());
        tiff_be[18..20].copy_from_slice(&2048u16.to_be_bytes());
        tiff_be[22..24].copy_from_slice(&257u16.to_be_bytes());
        tiff_be[24..26].copy_from_slice(&4u16.to_be_bytes());
        tiff_be[26..30].copy_from_slice(&1u32.to_be_bytes());
        tiff_be[30..34].copy_from_slice(&1536u32.to_be_bytes());
        assert_eq!(parse_image_dimensions(&tiff_be), Some((2048, 1536)));

        // Invalid / truncated inputs
        assert_eq!(parse_image_dimensions(&[]), None);
        assert_eq!(parse_image_dimensions(&png[..16]), None);
        assert_eq!(parse_image_dimensions(&jpg[..4]), None);
        assert_eq!(parse_image_dimensions(b"RIFF\x00\x00\x00\x00WEBP"), None);
        assert_eq!(parse_image_dimensions(b"GIF89a\x01\x00"), None);
        assert_eq!(parse_image_dimensions(b"BM\x00\x00"), None);
        assert_eq!(parse_image_dimensions(b"II*\0\x08\x00"), None);
    }

    #[test]
    fn stream_downscale_matches_triangle_resize_and_skips_small_images() {
        let wave = |n: u32| (127.0 + 120.0 * (f64::from(n) / 40.0).sin()) as u8;
        let small = DynamicImage::ImageRgb8(ImageBuffer::from_pixel(200, 100, Rgb([10, 20, 30])));
        let small_png = encode_png_with(&small, CompressionType::Fast, PngFilter::NoFilter);
        assert!(stream_downscale_png(&small_png, 480).is_none());

        let cases = [
            (
                DynamicImage::ImageRgb8(ImageBuffer::from_fn(3_456, 2_234, |x, y| {
                    Rgb([wave(x), wave(y), wave(x + y)])
                })),
                CompressionType::Fast,
                PngFilter::Paeth,
            ),
            (
                DynamicImage::ImageRgba8(ImageBuffer::from_fn(1_000, 2_999, |x, y| {
                    Rgba([wave(x), wave(y), wave(x + y), 200])
                })),
                CompressionType::Best,
                PngFilter::Adaptive,
            ),
            (
                DynamicImage::ImageRgba8(ImageBuffer::from_fn(2_880, 30, |x, y| {
                    Rgba([wave(x), wave(y), wave(x + y), 128])
                })),
                CompressionType::Uncompressed,
                PngFilter::Sub,
            ),
            (
                DynamicImage::ImageLuma8(ImageBuffer::from_fn(1_200, 900, |x, y| {
                    Luma([wave(x + y * 2)])
                })),
                CompressionType::Fast,
                PngFilter::Up,
            ),
        ];

        for (picture, compression, filter) in cases {
            let png = encode_png_with(&picture, compression, filter);
            let (fast, orig_w, orig_h) = stream_downscale_png(&png, 480).unwrap();
            assert_eq!((orig_w, orig_h), (picture.width(), picture.height()));
            if matches!(picture, DynamicImage::ImageRgb8(_)) {
                assert!(fast.as_rgba8().is_some(), "RGB8 PNG should emit RGBA8");
            }

            let slow = picture.resize(480, 480, FilterType::Triangle);
            assert_eq!((fast.width(), fast.height()), (slow.width(), slow.height()));
            let fast_rgba = fast.to_rgba8();
            let slow_rgba = slow.to_rgba8();
            let max_diff = fast_rgba
                .as_raw()
                .iter()
                .zip(slow_rgba.as_raw().iter())
                .map(|(a, b)| a.abs_diff(*b))
                .max()
                .unwrap();
            let limit = if picture.width().max(picture.height()) / (2 * 480) >= 2 {
                10
            } else {
                2
            };
            assert!(
                max_diff <= limit,
                "{}x{} {:?}/{:?}: max_diff={max_diff} > {limit}",
                picture.width(),
                picture.height(),
                compression,
                filter
            );
        }

        // Multi-IDAT chunk PNG.
        let multi_src = DynamicImage::ImageRgb8(ImageBuffer::from_fn(1_024, 768, |x, y| {
            Rgb([wave(x), wave(y), wave(x + y)])
        }));
        let multi_png = split_idat_chunks(
            &encode_png_with(&multi_src, CompressionType::Fast, PngFilter::Avg),
            1_024,
        );
        let (fast, w, h) = stream_downscale_png(&multi_png, 480).unwrap();
        assert_eq!((w, h), (1_024, 768));
        assert!(
            fast.as_rgba8().is_some(),
            "RGB8 multi-IDAT PNG should emit RGBA8"
        );
        let slow = multi_src.resize(480, 480, FilterType::Triangle);
        let fast_rgba = fast.to_rgba8();
        let slow_rgba = slow.to_rgba8();
        let max_diff = fast_rgba
            .as_raw()
            .iter()
            .zip(slow_rgba.as_raw().iter())
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap();
        assert!(max_diff <= 2, "multi-IDAT max_diff={max_diff}");

        // Truncated / corrupt PNG falls back cleanly.
        assert!(stream_downscale_png(&multi_png[..multi_png.len() - 16], 480).is_none());
    }
}
