//! SIMD-accelerated, Zstd-backed in-memory columnar search index (Structure-of-Arrays) ordered
//! newest-first by `items.recency`.
//!
//! Newer clips live uncompressed in a small hot arena; older clips are packed into fixed-size
//! Zstd-compressed cold blocks guarded by 64-bit ASCII character masks and a bit-sliced block
//! trigram filter so most queries skip nearly all cold decompression. Local-only
//! [`SourceContext`] text is stored in a separate arena (allocated lazily) and is never consulted
//! when an [`AgentPolicy`] is active.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::mem::size_of;
use std::ops::Range;
use std::str::FromStr;
use std::sync::{Arc, Mutex};

use memchr::memmem::Finder;
use shelf_core::{AgentPolicy, ParsedQuery, QueryTerm, append_folded_for_search, fold_for_search};
use shelf_protocol::{ClipItem, CodeLanguage, ContentKind, ItemDetails, ItemId, SourceContext};

use crate::StoreError;
use crate::address::site_of;
use crate::db::{ShelfStore, lossy_text, to_i64};

const FLAG_SAVED: u8 = 1 << 0;
const FLAG_LOCAL_ONLY: u8 = 1 << 1;
const FLAG_AGENT: u8 = 1 << 2;
const FLAG_HAS_PAGE: u8 = 1 << 3;
const FLAG_AWAY: u8 = 1 << 4;
const FLAG_RECEIVED: u8 = 1 << 5;
/// Set when the row's non-empty `source_name` matches `app_searchable_name[app_id]`, so we do not
/// duplicate it inside the row's text arena/block.
const FLAG_INDEX_APP_NAME: u8 = 1 << 6;

const NONE_U8: u8 = u8::MAX;
const NONE_U16: u16 = u16::MAX;
const HOT_BLOCK: u32 = u32::MAX;
/// Sentinel offset in [`CachedMatchedTexts::spans`] indicating the row lives uncompressed in
/// `hot_arena` and needs no copy in the cached text buffer.
const HOT_SPAN_SENTINEL: u32 = u32::MAX;
const MS_PER_DAY: u64 = 86_400_000;
const MAX_FACET_ITEMS: usize = 8;

/// Number of newest clips kept uncompressed in `hot_arena` during build/compact.
const HOT_CLIPS: usize = 1_024;
/// Number of older clips packed per Zstd-compressed cold block.
const COLD_BLOCK_SIZE: usize = 32;
/// Maximum number of matched rows whose folded text is snapshotted for zero-decompression
/// incremental narrowing.
const MAX_CACHED_TEXT_ROWS: usize = 512;
/// Maximum total bytes (folded text + context) retained per cached text snapshot.
const MAX_CACHED_TEXT_BYTES: usize = 256 * 1024;
/// Zstd compression level for cold blocks (fast build, high decompression throughput).
const COLD_ZSTD_LEVEL: i32 = 3;
/// Number of hash buckets in the bit-sliced cold-block trigram prefilter (power of 2).
const TRIGRAM_BUCKETS: usize = 8_192;
const TRIGRAM_MASK: usize = TRIGRAM_BUCKETS - 1;
/// Maximum day span (~22 years) using a dense zero-hashing histogram buffer.
const MAX_DENSE_DAY_SPAN: u32 = 8_192;
/// Maximum number of cached query signatures retained for prefix narrowing / backspace.
const MAX_CACHE_ENTRIES: usize = 4;

const BLOCK_UNKNOWN: u8 = 0;
const BLOCK_REJECTED: u8 = 1;
const BLOCK_LOADED: u8 = 2;

const CHAR_MASK_TABLE: [u64; 256] = build_char_mask_table();

const fn build_char_mask_table() -> [u64; 256] {
    let mut table = [0u64; 256];
    let mut bit = 0u32;
    let mut b = b'a';
    while b <= b'z' {
        table[b as usize] = 1u64 << bit;
        bit += 1;
        b += 1;
    }
    let mut d = b'0';
    while d <= b'9' {
        table[d as usize] = 1u64 << bit;
        bit += 1;
        d += 1;
    }
    let punct = *b" -_./:@#()[]{}=+*,;?!\"'<>\\$%";
    let mut i = 0;
    while i < punct.len() {
        table[punct[i] as usize] = 1u64 << bit;
        bit += 1;
        i += 1;
    }
    table
}

#[inline]
fn compute_char_mask(bytes: &[u8]) -> u64 {
    let mut mask = 0u64;
    for &b in bytes {
        mask |= CHAR_MASK_TABLE[usize::from(b)];
    }
    mask
}

#[inline]
fn trigram_bucket(b0: u8, b1: u8, b2: u8) -> usize {
    let v = u32::from(b0) | (u32::from(b1) << 8) | (u32::from(b2) << 16);
    ((v.wrapping_mul(0x9E37_79B1)) >> 19) as usize & TRIGRAM_MASK
}

#[inline]
const fn app_bloom_bit(app_id: u16) -> u64 {
    1u64 << (app_id & 63)
}

#[inline]
fn day_of(ts_ms: u64) -> u32 {
    u32::try_from(ts_ms / MS_PER_DAY).unwrap_or(0)
}

/// Controls optional aggregation work during [`MemIndex::search_with_options`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchOptions {
    /// Whether to compute top app, site, language, and device facet lists.
    pub include_facets: bool,
    /// Whether to compute the sorted daily clip-count histogram.
    pub include_day_histogram: bool,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            include_facets: true,
            include_day_histogram: true,
        }
    }
}

/// Detailed heap-memory breakdown reported by [`MemIndex::stats`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MemIndexStats {
    /// Number of indexed clips.
    pub clip_count: usize,
    /// Number of clips whose folded text currently lives in `hot_arena`.
    pub hot_clips: usize,
    /// Number of Zstd-compressed cold blocks.
    pub cold_blocks: usize,
    /// Total estimated heap bytes allocated by this index (including cache).
    pub total_bytes: usize,
    /// Allocated capacity of the uncompressed hot text arena.
    pub hot_arena_bytes: usize,
    /// Allocated capacity of the flat compressed cold-block buffer.
    pub cold_compressed_bytes: usize,
    /// Total uncompressed text bytes stored across all cold blocks.
    pub cold_uncompressed_bytes: usize,
    /// Uncompressed folded text bytes represented by the index (`hot_arena.len() + cold_uncompressed_bytes`).
    pub raw_uncompressed_text_bytes: usize,
    /// Allocated capacity of the lazily created local-only context arena.
    pub ctx_arena_bytes: usize,
    /// Allocated capacity of per-row columnar metadata and `char_mask` vectors.
    pub column_bytes: usize,
    /// Allocated capacity of cold-block descriptors and bit-sliced trigram filter.
    pub filter_bytes: usize,
    /// Allocated capacity of interned app, site, and device lookup tables.
    pub intern_bytes: usize,
    /// Estimated heap bytes held by the incremental search cache.
    pub cached_bytes: usize,
}

/// Aggregated result of a [`MemIndex::search`] call.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemSearchResult {
    /// Matching item IDs for the requested `(offset, limit)` window, newest-first.
    pub ids: Vec<ItemId>,
    /// Matching `updated_at_ms` timestamps parallel to `ids` so callers detect re-copied clips.
    pub recencies_ms: Vec<u64>,
    /// Total number of matching items across the whole index.
    pub total_matches: usize,
    /// Oldest `updated_at_ms` among all matches.
    pub oldest_ms: Option<u64>,
    /// Newest `updated_at_ms` among all matches.
    pub newest_ms: Option<u64>,
    /// Number of matching items that are saved/starred.
    pub saved_count: usize,
    /// Top matching source apps as `(display_name, count)`.
    pub top_apps: Vec<(String, usize)>,
    /// Top matching web sites as `(site, count)`.
    pub top_sites: Vec<(String, usize)>,
    /// Top matching code languages as `(language, count)`.
    pub top_langs: Vec<(CodeLanguage, usize)>,
    /// Top matching origin devices as `(device, count)`.
    pub top_devices: Vec<(String, usize)>,
    /// Compact daily clip counts `(unix_day, count)` sorted ascending by day.
    pub day_histogram: Vec<(u32, u16)>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct RowTextRef {
    /// `HOT_BLOCK` for `hot_arena`, otherwise an index into `cold_blocks`.
    block_id: u32,
    /// Byte offset within `hot_arena` or within the decompressed cold block.
    offset: u32,
    /// Byte length of the row's folded text.
    len: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ColdBlock {
    data_offset: u32,
    data_len: u32,
    uncompressed_len: u32,
    char_mask: u64,
    app_mask: u64,
    is_compressed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PolicyKey {
    blocked_bundles: Vec<String>,
}

impl PolicyKey {
    fn from_policy(policy: &AgentPolicy) -> Self {
        let mut blocked_bundles: Vec<String> = policy
            .blocked_bundles
            .iter()
            .map(|b| b.to_ascii_lowercase())
            .collect();
        blocked_bundles.sort_unstable();
        blocked_bundles.dedup();
        Self { blocked_bundles }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct QuerySignature {
    kind: Option<u8>,
    lang: Option<u8>,
    app_folded: Option<String>,
    site_folded: Option<String>,
    device_folded: Option<String>,
    saved_only: bool,
    human_only: bool,
    agent_only: bool,
    has_page: bool,
    away_only: bool,
    source_mask: u8,
    after_recency: Option<i64>,
    before_recency: Option<i64>,
    recent_or_saved_recency: Option<i64>,
    pos_needles: Vec<String>,
    neg_needles: Vec<String>,
    policy_key: Option<PolicyKey>,
}

impl QuerySignature {
    fn narrows(&self, prev: &Self) -> bool {
        if self.policy_key != prev.policy_key {
            return false;
        }
        if prev.kind.is_some() && prev.kind != self.kind {
            return false;
        }
        if prev.lang.is_some() && prev.lang != self.lang {
            return false;
        }
        if prev.saved_only && !self.saved_only {
            return false;
        }
        if prev.human_only && !self.human_only {
            return false;
        }
        if prev.agent_only && !self.agent_only {
            return false;
        }
        if prev.has_page && !self.has_page {
            return false;
        }
        if prev.away_only && !self.away_only {
            return false;
        }
        // `source_mask` is an OR (union) filter: narrowing requires a non-empty subset.
        if prev.source_mask != 0
            && (self.source_mask == 0 || (self.source_mask & !prev.source_mask) != 0)
        {
            return false;
        }
        match (prev.after_recency, self.after_recency) {
            (None, _) => {}
            (Some(p), Some(s)) if s >= p => {}
            (Some(_), _) => return false,
        }
        match (prev.before_recency, self.before_recency) {
            (None, _) => {}
            (Some(p), Some(s)) if s <= p => {}
            (Some(_), _) => return false,
        }
        if prev.recent_or_saved_recency != self.recent_or_saved_recency {
            return false;
        }
        match (&prev.app_folded, &self.app_folded) {
            (None, _) => {}
            (Some(p), Some(s)) if s.contains(p.as_str()) => {}
            (Some(_), _) => return false,
        }
        match (&prev.site_folded, &self.site_folded) {
            (None, _) => {}
            (Some(p), Some(s)) if s.starts_with(p.as_str()) || s.contains(&format!(".{p}")) => {}
            (Some(_), _) => return false,
        }
        match (&prev.device_folded, &self.device_folded) {
            (None, _) => {}
            (Some(p), Some(s)) if s.contains(p.as_str()) => {}
            (Some(_), _) => return false,
        }
        for p in &prev.pos_needles {
            if !self.pos_needles.iter().any(|s| s.contains(p.as_str())) {
                return false;
            }
        }
        for p in &prev.neg_needles {
            if !self.neg_needles.iter().any(|s| p.contains(s.as_str())) {
                return false;
            }
        }
        true
    }

    fn is_unfiltered(&self) -> bool {
        self.kind.is_none()
            && self.lang.is_none()
            && self.app_folded.is_none()
            && self.site_folded.is_none()
            && self.device_folded.is_none()
            && !self.saved_only
            && !self.human_only
            && !self.agent_only
            && !self.has_page
            && !self.away_only
            && self.source_mask == 0
            && self.after_recency.is_none()
            && self.before_recency.is_none()
            && self.recent_or_saved_recency.is_none()
            && self.pos_needles.is_empty()
            && self.neg_needles.is_empty()
            && self.policy_key.is_none()
    }

    fn heap_bytes(&self) -> usize {
        self.app_folded.as_ref().map_or(0, String::capacity)
            + self.site_folded.as_ref().map_or(0, String::capacity)
            + self.device_folded.as_ref().map_or(0, String::capacity)
            + self.pos_needles.iter().map(String::capacity).sum::<usize>()
            + self.pos_needles.capacity() * size_of::<String>()
            + self.neg_needles.iter().map(String::capacity).sum::<usize>()
            + self.neg_needles.capacity() * size_of::<String>()
            + self.policy_key.as_ref().map_or(0, |pk| {
                pk.blocked_bundles.capacity() * size_of::<String>()
                    + pk.blocked_bundles
                        .iter()
                        .map(String::capacity)
                        .sum::<usize>()
            })
    }
}

#[derive(Debug, Clone)]
struct CachedMatchedTexts {
    data: Vec<u8>,
    spans: Vec<(u32, u32)>,
}

impl CachedMatchedTexts {
    fn heap_bytes(&self) -> usize {
        self.data.capacity() + self.spans.capacity() * size_of::<(u32, u32)>()
    }
}

#[derive(Debug, Clone)]
struct CachedSearch {
    generation: u64,
    sig: QuerySignature,
    matched_rows: Arc<[u32]>,
    texts: Option<Arc<CachedMatchedTexts>>,
    oldest_ms: Option<u64>,
    newest_ms: Option<u64>,
    saved_count: usize,
}

impl CachedSearch {
    fn heap_bytes(&self) -> usize {
        size_of::<Self>()
            + self.sig.heap_bytes()
            + self.matched_rows.len() * size_of::<u32>()
            + self
                .texts
                .as_ref()
                .map_or(0, |t| size_of::<CachedMatchedTexts>() + t.heap_bytes())
    }
}

enum CacheHit {
    Exact(Box<CachedSearch>),
    Narrow(Arc<[u32]>, Option<Arc<CachedMatchedTexts>>),
    Miss,
}

/// Columnar (SoA) in-memory search and faceting index ordered newest-first by `recency`.
#[derive(Default)]
pub struct MemIndex {
    hot_arena: Vec<u8>,
    cold_data: Vec<u8>,
    cold_blocks: Vec<ColdBlock>,
    /// Transposed bitset over cold block indices: `trigram_bits[bucket * trigram_words + word]`.
    trigram_bits: Vec<u64>,
    trigram_words: usize,
    cold_has_ctx: bool,
    ctx_arena: Vec<u8>,
    recency: Vec<i64>,
    updated_at_ms: Vec<u64>,
    ids: Vec<ItemId>,
    kinds: Vec<u8>,
    langs: Vec<u8>,
    flags: Vec<u8>,
    app_ids: Vec<u16>,
    site_ids: Vec<u16>,
    device_ids: Vec<u16>,
    text_refs: Vec<RowTextRef>,
    /// Lazily allocated only when at least one row carries non-empty `SourceContext`.
    ctx_spans: Vec<(u32, u32)>,
    /// Exact 64-bit ASCII mask for non-ctx searchable text (including `app_char_mask` when
    /// `FLAG_INDEX_APP_NAME` is set).
    char_mask: Vec<u64>,
    /// Lazily allocated only when at least one row carries non-empty `SourceContext`.
    ctx_char_mask: Vec<u64>,
    /// Interned `(display_folded, bundle_folded)` for `app:` filtering.
    apps: Vec<(String, String)>,
    /// Folded `a.name` only (empty when SQLite `a.name` was missing), for exact FTS parity.
    app_searchable_name: Vec<String>,
    app_char_masks: Vec<u64>,
    app_display: Vec<String>,
    app_lookup: HashMap<String, u16>,
    sites: Vec<String>,
    site_lookup: HashMap<String, u16>,
    devices: Vec<String>,
    device_display: Vec<String>,
    device_lookup: HashMap<String, u16>,
    min_day: u32,
    max_day: u32,
    generation: u64,
    cache: Mutex<Vec<CachedSearch>>,
    /// Reusable Zstd decompressor and scratch buffer so repeated cold-block searches avoid
    /// allocating a fresh ~160 KiB DCtx and scratch `Vec` on every keystroke.
    decompress_pool: Mutex<Option<(zstd::bulk::Decompressor<'static>, Vec<u8>)>>,
}

impl fmt::Debug for MemIndex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MemIndex")
            .field("clip_count", &self.ids.len())
            .field("cold_blocks", &self.cold_blocks.len())
            .field("hot_arena_len", &self.hot_arena.len())
            .field("cold_data_len", &self.cold_data.len())
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

impl Clone for MemIndex {
    fn clone(&self) -> Self {
        Self {
            hot_arena: self.hot_arena.clone(),
            cold_data: self.cold_data.clone(),
            cold_blocks: self.cold_blocks.clone(),
            trigram_bits: self.trigram_bits.clone(),
            trigram_words: self.trigram_words,
            cold_has_ctx: self.cold_has_ctx,
            ctx_arena: self.ctx_arena.clone(),
            recency: self.recency.clone(),
            updated_at_ms: self.updated_at_ms.clone(),
            ids: self.ids.clone(),
            kinds: self.kinds.clone(),
            langs: self.langs.clone(),
            flags: self.flags.clone(),
            app_ids: self.app_ids.clone(),
            site_ids: self.site_ids.clone(),
            device_ids: self.device_ids.clone(),
            text_refs: self.text_refs.clone(),
            ctx_spans: self.ctx_spans.clone(),
            char_mask: self.char_mask.clone(),
            ctx_char_mask: self.ctx_char_mask.clone(),
            apps: self.apps.clone(),
            app_searchable_name: self.app_searchable_name.clone(),
            app_char_masks: self.app_char_masks.clone(),
            app_display: self.app_display.clone(),
            app_lookup: self.app_lookup.clone(),
            sites: self.sites.clone(),
            site_lookup: self.site_lookup.clone(),
            devices: self.devices.clone(),
            device_display: self.device_display.clone(),
            device_lookup: self.device_lookup.clone(),
            min_day: self.min_day,
            max_day: self.max_day,
            generation: self.generation,
            cache: Mutex::new(Vec::new()),
            decompress_pool: Mutex::new(None),
        }
    }
}

struct ColdBlockBuilder {
    block_buf: Vec<u8>,
    comp_buf: Vec<u8>,
    pending_rows: Vec<(usize, u32, u32)>,
    char_mask: u64,
    app_mask: u64,
    compressor: Option<zstd::bulk::Compressor<'static>>,
    trigram_words: usize,
}

impl ColdBlockBuilder {
    fn new(expected_blocks: usize) -> Self {
        let trigram_words = expected_blocks.div_ceil(64);
        Self {
            block_buf: Vec::with_capacity(COLD_BLOCK_SIZE * 768),
            comp_buf: Vec::with_capacity(COLD_BLOCK_SIZE * 512),
            pending_rows: Vec::with_capacity(COLD_BLOCK_SIZE),
            char_mask: 0,
            app_mask: 0,
            compressor: zstd::bulk::Compressor::new(COLD_ZSTD_LEVEL).ok(),
            trigram_words,
        }
    }

    fn push_row(
        &mut self,
        idx: &mut MemIndex,
        row_idx: usize,
        parts: (Option<&str>, &str, Option<&str>),
        row_flags: u8,
        app_id: u16,
    ) -> u64 {
        let (title, search_text, inline_source_name) = parts;
        if !self.block_buf.is_empty() {
            self.block_buf.push(0);
        }
        let start = u32::try_from(self.block_buf.len()).unwrap_or(u32::MAX);
        append_folded_parts(&mut self.block_buf, title, search_text, inline_source_name);
        let end = u32::try_from(self.block_buf.len()).unwrap_or(u32::MAX);
        let len = end.saturating_sub(start);

        let text_slice = &self.block_buf[start as usize..end as usize];
        let mut row_mask = compute_char_mask(text_slice);
        if (row_flags & FLAG_INDEX_APP_NAME) != 0 && app_id != NONE_U16 {
            row_mask |= idx.app_char_masks[usize::from(app_id)];
            self.app_mask |= app_bloom_bit(app_id);
        }
        self.char_mask |= row_mask;
        self.pending_rows.push((row_idx, start, len));

        if self.pending_rows.len() >= COLD_BLOCK_SIZE {
            self.flush(idx);
        }
        row_mask
    }

    fn push_raw_bytes(
        &mut self,
        idx: &mut MemIndex,
        row_idx: usize,
        folded_bytes: &[u8],
        row_mask: u64,
        row_flags: u8,
        app_id: u16,
    ) {
        if !self.block_buf.is_empty() {
            self.block_buf.push(0);
        }
        let start = u32::try_from(self.block_buf.len()).unwrap_or(u32::MAX);
        self.block_buf.extend_from_slice(folded_bytes);
        let end = u32::try_from(self.block_buf.len()).unwrap_or(u32::MAX);
        let len = end.saturating_sub(start);

        if (row_flags & FLAG_INDEX_APP_NAME) != 0 && app_id != NONE_U16 {
            self.app_mask |= app_bloom_bit(app_id);
        }
        self.char_mask |= row_mask;
        self.pending_rows.push((row_idx, start, len));

        if self.pending_rows.len() >= COLD_BLOCK_SIZE {
            self.flush(idx);
        }
    }

    fn flush(&mut self, idx: &mut MemIndex) {
        if self.pending_rows.is_empty() {
            return;
        }
        let block_idx = u32::try_from(idx.cold_blocks.len()).unwrap_or(u32::MAX);
        let block_idx_usize = block_idx as usize;

        let needed_words = (block_idx_usize / 64) + 1;
        if needed_words > idx.trigram_words {
            let mut grown = vec![0u64; TRIGRAM_BUCKETS * needed_words];
            if idx.trigram_words > 0 {
                for bucket in 0..TRIGRAM_BUCKETS {
                    let old_off = bucket * idx.trigram_words;
                    let new_off = bucket * needed_words;
                    grown[new_off..new_off + idx.trigram_words]
                        .copy_from_slice(&idx.trigram_bits[old_off..old_off + idx.trigram_words]);
                }
            }
            idx.trigram_bits = grown;
            idx.trigram_words = needed_words;
            self.trigram_words = needed_words;
        }

        let word = block_idx_usize / 64;
        let bit = 1u64 << (block_idx_usize & 63);
        let tw = idx.trigram_words;
        for &(row_idx, off, len) in &self.pending_rows {
            idx.text_refs[row_idx] = RowTextRef {
                block_id: block_idx,
                offset: off,
                len,
            };
            let slice = &self.block_buf[off as usize..(off + len) as usize];
            for w in slice.windows(3) {
                let bucket = trigram_bucket(w[0], w[1], w[2]);
                idx.trigram_bits[bucket * tw + word] |= bit;
            }
        }

        let raw_len = self.block_buf.len();
        let data_offset = u32::try_from(idx.cold_data.len()).unwrap_or(u32::MAX);
        let mut is_compressed = false;
        let written_len = if raw_len > 0 {
            let bound = raw_len + (raw_len >> 7) + 256;
            self.comp_buf.clear();
            self.comp_buf.reserve(bound);
            if let Some(comp) = self.compressor.as_mut()
                && comp
                    .compress_to_buffer(&self.block_buf, &mut self.comp_buf)
                    .is_ok()
                && self.comp_buf.len() < raw_len
            {
                idx.cold_data.extend_from_slice(&self.comp_buf);
                is_compressed = true;
                self.comp_buf.len()
            } else {
                idx.cold_data.extend_from_slice(&self.block_buf);
                raw_len
            }
        } else {
            0
        };

        idx.cold_blocks.push(ColdBlock {
            data_offset,
            data_len: u32::try_from(written_len).unwrap_or(u32::MAX),
            uncompressed_len: u32::try_from(raw_len).unwrap_or(u32::MAX),
            char_mask: self.char_mask,
            app_mask: self.app_mask,
            is_compressed,
        });

        self.block_buf.clear();
        self.pending_rows.clear();
        self.char_mask = 0;
        self.app_mask = 0;
    }
}

impl MemIndex {
    /// Creates an empty columnar index.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of indexed clips.
    #[must_use]
    pub fn len(&self) -> usize {
        self.ids.len()
    }

    /// Returns `true` when no clips are indexed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    /// Returns `true` when at least one indexed clip originated on another device.
    #[must_use]
    pub fn has_other_device_clips(&self) -> bool {
        self.flags.iter().any(|&f| (f & FLAG_RECEIVED) != 0)
    }

    /// Drops cached search results and pooled decompression buffers to release transient memory
    /// during idle periods.
    pub fn clear_search_cache(&self) {
        if let Ok(mut guard) = self.cache.lock() {
            guard.clear();
            guard.shrink_to_fit();
        }
        if let Ok(mut pool) = self.decompress_pool.lock() {
            *pool = None;
        }
    }

    /// Exact sum of allocated heap bytes across all arenas, columns, filters, intern tables, and
    /// cached search entries.
    #[must_use]
    pub fn estimated_heap_bytes(&self) -> usize {
        self.stats().total_bytes
    }

    /// Returns a detailed breakdown of heap memory usage for this index.
    #[must_use]
    pub fn stats(&self) -> MemIndexStats {
        let hot_clips = self
            .text_refs
            .iter()
            .filter(|r| r.block_id == HOT_BLOCK)
            .count();
        let cold_uncompressed_bytes: usize = self
            .cold_blocks
            .iter()
            .map(|b| b.uncompressed_len as usize)
            .sum();
        let hot_arena_bytes = self.hot_arena.capacity();
        let cold_compressed_bytes = self.cold_data.capacity();
        let ctx_arena_bytes = self.ctx_arena.capacity();

        let column_bytes = self.recency.capacity() * size_of::<i64>()
            + self.updated_at_ms.capacity() * size_of::<u64>()
            + self.ids.capacity() * size_of::<ItemId>()
            + self.kinds.capacity() * size_of::<u8>()
            + self.langs.capacity() * size_of::<u8>()
            + self.flags.capacity() * size_of::<u8>()
            + self.app_ids.capacity() * size_of::<u16>()
            + self.site_ids.capacity() * size_of::<u16>()
            + self.device_ids.capacity() * size_of::<u16>()
            + self.text_refs.capacity() * size_of::<RowTextRef>()
            + self.ctx_spans.capacity() * size_of::<(u32, u32)>()
            + self.char_mask.capacity() * size_of::<u64>()
            + self.ctx_char_mask.capacity() * size_of::<u64>();

        let filter_bytes = self.cold_blocks.capacity() * size_of::<ColdBlock>()
            + self.trigram_bits.capacity() * size_of::<u64>();

        let intern_bytes = self.apps.capacity() * size_of::<(String, String)>()
            + self
                .apps
                .iter()
                .map(|(a, b)| a.capacity() + b.capacity())
                .sum::<usize>()
            + vec_string_bytes(&self.app_searchable_name)
            + self.app_char_masks.capacity() * size_of::<u64>()
            + vec_string_bytes(&self.app_display)
            + map_str_u16_bytes(&self.app_lookup)
            + vec_string_bytes(&self.sites)
            + map_str_u16_bytes(&self.site_lookup)
            + vec_string_bytes(&self.devices)
            + vec_string_bytes(&self.device_display)
            + map_str_u16_bytes(&self.device_lookup);

        let cached_bytes = self.cache.lock().map_or(0, |guard| {
            guard.capacity() * size_of::<CachedSearch>()
                + guard.iter().map(CachedSearch::heap_bytes).sum::<usize>()
        }) + self.decompress_pool.lock().map_or(0, |pool| {
            pool.as_ref().map_or(0, |(_, scratch)| scratch.capacity())
        });

        let total_bytes = hot_arena_bytes
            + cold_compressed_bytes
            + ctx_arena_bytes
            + column_bytes
            + filter_bytes
            + intern_bytes
            + cached_bytes;

        MemIndexStats {
            clip_count: self.ids.len(),
            hot_clips,
            cold_blocks: self.cold_blocks.len(),
            total_bytes,
            hot_arena_bytes,
            cold_compressed_bytes,
            cold_uncompressed_bytes,
            raw_uncompressed_text_bytes: self.hot_arena.len() + cold_uncompressed_bytes,
            ctx_arena_bytes,
            column_bytes,
            filter_bytes,
            intern_bytes,
            cached_bytes,
        }
    }

    /// Rebuilds the hot arena, cold Zstd blocks, trigram filter, and shrinks all columns to drop
    /// dead bytes accumulated across incremental `upsert` and `remove` operations.
    pub fn compact(&mut self) {
        let n = self.ids.len();
        if n == 0 {
            self.hot_arena.clear();
            self.hot_arena.shrink_to_fit();
            self.cold_data.clear();
            self.cold_data.shrink_to_fit();
            self.cold_blocks.clear();
            self.cold_blocks.shrink_to_fit();
            self.trigram_bits.clear();
            self.trigram_bits.shrink_to_fit();
            self.trigram_words = 0;
            self.cold_has_ctx = false;
            self.ctx_arena.clear();
            self.ctx_arena.shrink_to_fit();
            self.ctx_spans.clear();
            self.ctx_spans.shrink_to_fit();
            self.ctx_char_mask.clear();
            self.ctx_char_mask.shrink_to_fit();
            self.min_day = 0;
            self.max_day = 0;
            self.bump_generation();
            return;
        }

        let old_hot = std::mem::take(&mut self.hot_arena);
        let old_cold_data = std::mem::take(&mut self.cold_data);
        let old_cold_blocks = std::mem::take(&mut self.cold_blocks);
        let old_refs = self.text_refs.clone();
        self.trigram_bits.clear();
        self.trigram_words = 0;
        self.cold_has_ctx = false;

        let cold_count = n.saturating_sub(HOT_CLIPS);
        let expected_blocks = cold_count.div_ceil(COLD_BLOCK_SIZE);
        let mut builder = ColdBlockBuilder::new(expected_blocks);
        if expected_blocks > 0 {
            self.trigram_bits = vec![0u64; TRIGRAM_BUCKETS * builder.trigram_words];
            self.trigram_words = builder.trigram_words;
        }

        let mut decompressor = zstd::bulk::Decompressor::new().ok();
        let mut scratch = Vec::new();
        let mut loaded_block: u32 = HOT_BLOCK;

        let mut new_ctx_arena = Vec::new();
        let has_any_ctx = !self.ctx_spans.is_empty() && self.ctx_spans.iter().any(|&(_, l)| l > 0);
        if !has_any_ctx {
            self.ctx_arena.clear();
            self.ctx_spans.clear();
            self.ctx_char_mask.clear();
        }

        let mut min_day = u32::MAX;
        let mut max_day = 0u32;

        for i in 0..n {
            let d = day_of(self.updated_at_ms[i]);
            min_day = min_day.min(d);
            max_day = max_day.max(d);

            let r = old_refs[i];
            let raw_slice: &[u8] = if r.block_id == HOT_BLOCK {
                slice_checked(&old_hot, r.offset, r.len)
            } else {
                if loaded_block != r.block_id {
                    if decompress_block(
                        &old_cold_data,
                        &old_cold_blocks,
                        r.block_id,
                        decompressor.as_mut(),
                        &mut scratch,
                    ) {
                        loaded_block = r.block_id;
                    } else {
                        scratch.clear();
                        loaded_block = HOT_BLOCK;
                    }
                }
                slice_checked(&scratch, r.offset, r.len)
            };

            if i < HOT_CLIPS {
                let off = u32::try_from(self.hot_arena.len()).unwrap_or(u32::MAX);
                self.hot_arena.extend_from_slice(raw_slice);
                let len = u32::try_from(raw_slice.len()).unwrap_or(u32::MAX);
                self.text_refs[i] = RowTextRef {
                    block_id: HOT_BLOCK,
                    offset: off,
                    len,
                };
            } else {
                if has_any_ctx && self.ctx_spans[i].1 > 0 {
                    self.cold_has_ctx = true;
                }
                builder.push_raw_bytes(
                    self,
                    i,
                    raw_slice,
                    self.char_mask[i],
                    self.flags[i],
                    self.app_ids[i],
                );
            }

            if has_any_ctx {
                let (coff, clen) = self.ctx_spans[i];
                if clen > 0 {
                    let cs = slice_checked(&self.ctx_arena, coff, clen);
                    let noff = u32::try_from(new_ctx_arena.len()).unwrap_or(u32::MAX);
                    new_ctx_arena.extend_from_slice(cs);
                    self.ctx_spans[i] = (noff, clen);
                } else {
                    self.ctx_spans[i] = (0, 0);
                }
            }
        }
        builder.flush(self);
        if has_any_ctx {
            self.ctx_arena = new_ctx_arena;
        }
        self.min_day = min_day;
        self.max_day = max_day;
        self.shrink_all();
        self.bump_generation();
    }

    /// Inserts or replaces a clip in recency-descending order.
    pub fn upsert(
        &mut self,
        item: &ClipItem,
        recency: i64,
        ctx: Option<&SourceContext>,
        is_away: bool,
    ) {
        self.upsert_with_origin(item, recency, ctx, is_away, false);
    }

    /// Inserts or replaces a clip in recency-descending order, including whether it originated
    /// on another device.
    pub fn upsert_with_origin(
        &mut self,
        item: &ClipItem,
        recency: i64,
        ctx: Option<&SourceContext>,
        is_away: bool,
        is_received: bool,
    ) {
        self.remove(item.id);
        let was_empty = self.ids.is_empty();
        let pos = self.recency.partition_point(|&r| r > recency);

        let app_id = item
            .source_app
            .as_ref()
            .map_or(NONE_U16, |app| self.intern_app(&app.bundle_id, &app.name));
        let site_opt = item.source_url.as_deref().and_then(site_of);
        let site_id = site_opt
            .as_deref()
            .map_or(NONE_U16, |s| self.intern_site(s));
        let device_id = self.intern_device(item.origin_device.as_str(), None);

        let mut flags = 0u8;
        if item.is_saved {
            flags |= FLAG_SAVED;
        }
        if item.is_local_only {
            flags |= FLAG_LOCAL_ONLY;
        }
        if item.source_app.as_ref().is_some_and(|a| {
            a.bundle_id.len() >= 6 && a.bundle_id[..6].eq_ignore_ascii_case("agent.")
        }) {
            flags |= FLAG_AGENT;
        }
        if site_opt.is_some() {
            flags |= FLAG_HAS_PAGE;
        }
        if is_away {
            flags |= FLAG_AWAY;
        }
        if is_received {
            flags |= FLAG_RECEIVED;
        }

        let source_name = item.source_app.as_ref().map_or("", |a| a.name.as_str());
        let folded_source_name;
        let inline_source_name = if app_id != NONE_U16 && !source_name.is_empty() {
            folded_source_name = fold_for_search(source_name);
            if self.app_searchable_name[usize::from(app_id)] == folded_source_name {
                flags |= FLAG_INDEX_APP_NAME;
                None
            } else {
                Some(folded_source_name.as_str())
            }
        } else {
            None
        };

        let start = u32::try_from(self.hot_arena.len()).unwrap_or(u32::MAX);
        append_folded_parts(
            &mut self.hot_arena,
            item.title.as_deref(),
            &item.search_text,
            inline_source_name,
        );
        let end = u32::try_from(self.hot_arena.len()).unwrap_or(u32::MAX);
        let len = end.saturating_sub(start);
        let mut row_mask = compute_char_mask(&self.hot_arena[start as usize..end as usize]);
        if (flags & FLAG_INDEX_APP_NAME) != 0 && app_id != NONE_U16 {
            row_mask |= self.app_char_masks[usize::from(app_id)];
        }
        let text_ref = RowTextRef {
            block_id: HOT_BLOCK,
            offset: start,
            len,
        };

        let (ctx_span, ctx_mask) = ctx.map_or(((0, 0), 0), |c| {
            let span = append_folded_ctx(&mut self.ctx_arena, c);
            let mask = if span.1 > 0 {
                compute_char_mask(slice_checked(&self.ctx_arena, span.0, span.1))
            } else {
                0
            };
            (span, mask)
        });

        let lang_code = match &item.details {
            ItemDetails::Code(meta) => encode_lang(meta.language),
            _ => NONE_U8,
        };

        let row_count_before = self.ids.len();
        self.recency.insert(pos, recency);
        self.updated_at_ms.insert(pos, item.updated_at_ms);
        self.ids.insert(pos, item.id);
        self.kinds.insert(pos, encode_kind(item.kind));
        self.langs.insert(pos, lang_code);
        self.flags.insert(pos, flags);
        self.app_ids.insert(pos, app_id);
        self.site_ids.insert(pos, site_id);
        self.device_ids.insert(pos, device_id);
        self.text_refs.insert(pos, text_ref);
        self.char_mask.insert(pos, row_mask);

        if ctx_span.1 > 0 && self.ctx_spans.is_empty() {
            self.ctx_spans.resize(row_count_before, (0, 0));
            self.ctx_char_mask.resize(row_count_before, 0);
        }
        if !self.ctx_spans.is_empty() {
            self.ctx_spans.insert(pos, ctx_span);
            self.ctx_char_mask.insert(pos, ctx_mask);
        }

        let d = day_of(item.updated_at_ms);
        if was_empty {
            self.min_day = d;
            self.max_day = d;
        } else {
            self.min_day = self.min_day.min(d);
            self.max_day = self.max_day.max(d);
        }
        self.bump_generation();
    }

    /// Removes `id` from the index if present.
    pub fn remove(&mut self, id: ItemId) {
        let Some(pos) = self.ids.iter().position(|&existing| existing == id) else {
            return;
        };
        self.recency.remove(pos);
        self.updated_at_ms.remove(pos);
        self.ids.remove(pos);
        self.kinds.remove(pos);
        self.langs.remove(pos);
        self.flags.remove(pos);
        self.app_ids.remove(pos);
        self.site_ids.remove(pos);
        self.device_ids.remove(pos);
        self.text_refs.remove(pos);
        self.char_mask.remove(pos);
        if !self.ctx_spans.is_empty() {
            self.ctx_spans.remove(pos);
            self.ctx_char_mask.remove(pos);
        }
        self.bump_generation();
    }

    /// Updates the saved/starred flag for `id` in place.
    pub fn set_saved(&mut self, id: ItemId, saved: bool) {
        if let Some(pos) = self.ids.iter().position(|&existing| existing == id) {
            let old = self.flags[pos];
            let new = if saved {
                old | FLAG_SAVED
            } else {
                old & !FLAG_SAVED
            };
            if new != old {
                self.flags[pos] = new;
                self.bump_generation();
            }
        }
    }

    /// Searches, filters, facets, and builds the daily histogram across the whole index.
    #[must_use]
    pub fn search(
        &self,
        query: &ParsedQuery,
        policy: Option<&AgentPolicy>,
        limit: usize,
        offset: usize,
    ) -> MemSearchResult {
        self.search_with_options(query, policy, limit, offset, SearchOptions::default())
    }

    /// Searches and filters the index, optionally skipping facets and/or the daily histogram.
    #[must_use]
    pub fn search_with_options(
        &self,
        query: &ParsedQuery,
        policy: Option<&AgentPolicy>,
        limit: usize,
        offset: usize,
        options: SearchOptions,
    ) -> MemSearchResult {
        let mut out = MemSearchResult::default();
        if query.is_unsearchable() || policy.is_some_and(|p| !p.allow_read) {
            return out;
        }

        let want_kind = query.kind.map(encode_kind);
        let want_lang = query.lang.map(encode_lang);
        let after_recency = query.after_ms.map(to_i64);
        let before_recency = query.before_ms.map(to_i64);
        let recent_or_saved_recency = query.recent_or_saved_after_ms.map(to_i64);
        let source_mask = {
            let mut mask = 0u8;
            if query.sources.web {
                mask |= FLAG_HAS_PAGE;
            }
            if query.sources.agent {
                mask |= FLAG_AGENT;
            }
            if query.sources.other_device {
                mask |= FLAG_RECEIVED;
            }
            mask
        };

        let app_folded = query.app.as_deref().map(fold_for_search);
        let site_folded = query.site.as_deref().map(fold_for_search);
        let device_folded = query.device.as_deref().map(fold_for_search);

        let pos_needles: Vec<String> = query
            .terms
            .iter()
            .map(|term| match term {
                QueryTerm::Token(s) | QueryTerm::Phrase(s) => fold_for_search(s.trim()),
            })
            .filter(|s| !s.is_empty())
            .collect();
        let neg_needles: Vec<String> = query
            .excluded_terms
            .iter()
            .map(|s| fold_for_search(s.trim()))
            .filter(|s| !s.is_empty())
            .collect();

        let policy_key = policy.map(PolicyKey::from_policy);
        let sig = QuerySignature {
            kind: want_kind,
            lang: want_lang,
            app_folded,
            site_folded,
            device_folded,
            saved_only: query.saved_only,
            human_only: query.human_only,
            agent_only: query.agent_only,
            has_page: query.has_page,
            away_only: query.away_only,
            source_mask,
            after_recency,
            before_recency,
            recent_or_saved_recency,
            pos_needles,
            neg_needles,
            policy_key,
        };

        let cache_hit = self.lookup_cache(&sig);
        let mut candidates: Option<Arc<[u32]>> = None;
        let mut narrow_texts: Option<Arc<CachedMatchedTexts>> = None;
        let mut exact_entry: Option<CachedSearch> = None;
        match cache_hit {
            CacheHit::Exact(entry) => {
                if !options.include_facets && !options.include_day_histogram {
                    out.total_matches = entry.matched_rows.len();
                    out.oldest_ms = entry.oldest_ms;
                    out.newest_ms = entry.newest_ms;
                    out.saved_count = entry.saved_count;
                    if limit > 0 && offset < entry.matched_rows.len() {
                        for &idx in entry.matched_rows.iter().skip(offset).take(limit) {
                            let row = idx as usize;
                            out.ids.push(self.ids[row]);
                            out.recencies_ms.push(self.updated_at_ms[row]);
                        }
                    }
                    return out;
                }
                exact_entry = Some(*entry);
            }
            CacheHit::Narrow(rows, texts) => {
                if rows.is_empty() {
                    self.store_cache(CachedSearch {
                        generation: self.generation,
                        sig,
                        matched_rows: rows,
                        texts: None,
                        oldest_ms: None,
                        newest_ms: None,
                        saved_count: 0,
                    });
                    return out;
                }
                candidates = Some(rows);
                narrow_texts = texts;
            }
            CacheHit::Miss => {}
        }

        let mut app_counts = if options.include_facets {
            vec![0u32; self.apps.len()]
        } else {
            Vec::new()
        };
        let mut site_counts = if options.include_facets {
            vec![0u32; self.sites.len()]
        } else {
            Vec::new()
        };
        let mut lang_counts = [0u32; 17];
        let mut device_counts = if options.include_facets {
            vec![0u32; self.devices.len()]
        } else {
            Vec::new()
        };

        let use_dense_days = options.include_day_histogram
            && !self.ids.is_empty()
            && self.max_day >= self.min_day
            && (self.max_day - self.min_day) <= MAX_DENSE_DAY_SPAN;
        let dense_base = self.min_day;
        let mut dense_days = if use_dense_days {
            vec![0u16; (self.max_day - self.min_day + 1) as usize]
        } else {
            Vec::new()
        };
        let mut sparse_days: BTreeMap<u32, u16> = BTreeMap::new();

        let mut skipped = 0usize;

        if let Some(entry) = exact_entry {
            out.total_matches = entry.matched_rows.len();
            out.oldest_ms = entry.oldest_ms;
            out.newest_ms = entry.newest_ms;
            out.saved_count = entry.saved_count;
            for &row_u32 in entry.matched_rows.iter() {
                let i = row_u32 as usize;
                if options.include_facets {
                    let app_id = self.app_ids[i];
                    if app_id != NONE_U16 {
                        app_counts[usize::from(app_id)] += 1;
                    }
                    let site_id = self.site_ids[i];
                    if site_id != NONE_U16 {
                        site_counts[usize::from(site_id)] += 1;
                    }
                    let lang = self.langs[i];
                    if usize::from(lang) < lang_counts.len() {
                        lang_counts[usize::from(lang)] += 1;
                    }
                    let device_id = self.device_ids[i];
                    if device_id != NONE_U16 {
                        device_counts[usize::from(device_id)] += 1;
                    }
                }
                if options.include_day_histogram {
                    let day = day_of(self.updated_at_ms[i]);
                    record_day(day, dense_base, &mut dense_days, &mut sparse_days);
                }
                if out.ids.len() < limit {
                    if skipped < offset {
                        skipped += 1;
                    } else {
                        out.ids.push(self.ids[i]);
                        out.recencies_ms.push(self.updated_at_ms[i]);
                    }
                }
            }
            self.finish_aggregations(
                &mut out,
                options,
                &app_counts,
                &site_counts,
                &lang_counts,
                &device_counts,
                dense_base,
                &dense_days,
                sparse_days,
            );
            return out;
        }

        let app_match: Option<Vec<bool>> = sig.app_folded.as_deref().map(|needle| {
            self.apps
                .iter()
                .map(|(name, bundle)| name.contains(needle) || bundle.contains(needle))
                .collect()
        });
        let site_match: Option<Vec<bool>> = sig.site_folded.as_deref().map(|needle| {
            let dot_needle = format!(".{needle}");
            self.sites
                .iter()
                .map(|s| s.starts_with(needle) || s.contains(&dot_needle))
                .collect()
        });
        let device_match: Option<Vec<bool>> = sig
            .device_folded
            .as_deref()
            .map(|needle| self.devices.iter().map(|d| d.contains(needle)).collect());

        let blocked_apps: Option<Vec<bool>> =
            policy
                .filter(|p| !p.blocked_bundles.is_empty())
                .map(|policy| {
                    let blocked: HashSet<String> = policy
                        .blocked_bundles
                        .iter()
                        .map(|b| b.to_ascii_lowercase())
                        .collect();
                    self.apps
                        .iter()
                        .map(|(_, bundle)| blocked.contains(bundle))
                        .collect()
                });

        let mut pos_req_mask = 0u64;
        let mut pos_scan_indices: Vec<usize> = Vec::new();
        for (p_idx, needle) in sig.pos_needles.iter().enumerate() {
            let bytes = needle.as_bytes();
            pos_req_mask |= compute_char_mask(bytes);
            if bytes.len() == 1 && CHAR_MASK_TABLE[usize::from(bytes[0])] != 0 {
                continue;
            }
            pos_scan_indices.push(p_idx);
        }

        let mut neg_exact_mask = 0u64;
        let mut neg_scan_indices: Vec<usize> = Vec::new();
        for (n_idx, needle) in sig.neg_needles.iter().enumerate() {
            let bytes = needle.as_bytes();
            if bytes.len() == 1 {
                let bit = CHAR_MASK_TABLE[usize::from(bytes[0])];
                if bit != 0 {
                    neg_exact_mask |= bit;
                    continue;
                }
            }
            neg_scan_indices.push(n_idx);
        }

        let needs_text_scan = !pos_scan_indices.is_empty() || !neg_scan_indices.is_empty();
        let pos_finders: Vec<Finder<'_>> = pos_scan_indices
            .iter()
            .map(|&idx| Finder::new(sig.pos_needles[idx].as_bytes()))
            .collect();
        let neg_finders: Vec<Finder<'_>> = neg_scan_indices
            .iter()
            .map(|&idx| Finder::new(sig.neg_needles[idx].as_bytes()))
            .collect();

        let pos_app_match: Vec<Vec<bool>> = if needs_text_scan && !self.apps.is_empty() {
            pos_scan_indices
                .iter()
                .map(|&idx| {
                    let needle = sig.pos_needles[idx].as_str();
                    self.app_searchable_name
                        .iter()
                        .map(|name| !name.is_empty() && name.contains(needle))
                        .collect()
                })
                .collect()
        } else {
            Vec::new()
        };
        let pos_app_bloom: Vec<u64> = pos_app_match
            .iter()
            .map(|matches| {
                let mut bloom = 0u64;
                for (app_idx, &matched) in matches.iter().enumerate() {
                    if matched {
                        bloom |= app_bloom_bit(app_idx as u16);
                    }
                }
                bloom
            })
            .collect();
        let neg_app_match: Vec<Vec<bool>> = if needs_text_scan && !self.apps.is_empty() {
            neg_scan_indices
                .iter()
                .map(|&idx| {
                    let needle = sig.neg_needles[idx].as_str();
                    self.app_searchable_name
                        .iter()
                        .map(|name| !name.is_empty() && name.contains(needle))
                        .collect()
                })
                .collect()
        } else {
            Vec::new()
        };

        // Precompute trigram bucket checks for positive needles with length >= 3.
        let pos_trigrams: Vec<Vec<usize>> = if needs_text_scan && !self.cold_blocks.is_empty() {
            pos_scan_indices
                .iter()
                .map(|&idx| {
                    let bytes = sig.pos_needles[idx].as_bytes();
                    if bytes.len() < 3 {
                        Vec::new()
                    } else {
                        let mut buckets: Vec<usize> = bytes
                            .windows(3)
                            .map(|w| trigram_bucket(w[0], w[1], w[2]))
                            .collect();
                        buckets.sort_unstable();
                        buckets.dedup();
                        buckets
                    }
                })
                .collect()
        } else {
            Vec::new()
        };

        let include_ctx = policy.is_none();
        let has_ctx = include_ctx && !self.ctx_spans.is_empty();
        let has_pos_or_neg_mask = pos_req_mask != 0 || neg_exact_mask != 0;
        let active_narrow_texts = narrow_texts.as_deref();

        let need_cold_pool =
            needs_text_scan && active_narrow_texts.is_none() && !self.cold_blocks.is_empty();
        let (mut decompressor, mut scratch) = if need_cold_pool
            && let Ok(mut pool) = self.decompress_pool.lock()
            && let Some((d, mut s)) = pool.take()
        {
            s.clear();
            (Some(d), s)
        } else {
            (None, Vec::new())
        };
        let mut loaded_block: u32 = HOT_BLOCK;
        let mut block_state: Vec<u8> = if need_cold_pool {
            vec![BLOCK_UNKNOWN; self.cold_blocks.len()]
        } else {
            Vec::new()
        };

        let mut matched_rows: Vec<u32> = Vec::with_capacity(
            candidates
                .as_ref()
                .map_or_else(|| self.ids.len().min(1024), |c| c.len()),
        );
        let mut capture_texts = needs_text_scan && !self.cold_blocks.is_empty();
        let mut cap_data: Vec<u8> = Vec::new();
        let mut cap_spans: Vec<(u32, u32)> = Vec::new();

        let full_len = self.ids.len();
        let scan_len = candidates.as_ref().map_or(full_len, |c| c.len());

        for pos in 0..scan_len {
            let i = candidates.as_ref().map_or(pos, |c| c[pos] as usize);

            let rec = self.recency[i];
            if let Some(after) = after_recency
                && rec < after
            {
                // Ordered strictly descending by recency, so no later row can match.
                break;
            }
            if let Some(before) = before_recency
                && rec >= before
            {
                continue;
            }

            let flags = self.flags[i];
            if let Some(cutoff) = recent_or_saved_recency
                && (flags & FLAG_SAVED) == 0
                && rec < cutoff
            {
                continue;
            }
            if policy.is_some() && (flags & FLAG_LOCAL_ONLY) != 0 {
                continue;
            }
            if sig.saved_only && (flags & FLAG_SAVED) == 0 {
                continue;
            }
            if sig.human_only && (flags & FLAG_AGENT) != 0 {
                continue;
            }
            if sig.agent_only && (flags & FLAG_AGENT) == 0 {
                continue;
            }
            if sig.has_page && (flags & FLAG_HAS_PAGE) == 0 {
                continue;
            }
            if sig.away_only && (flags & FLAG_AWAY) == 0 {
                continue;
            }
            if sig.source_mask != 0 && (flags & sig.source_mask) == 0 {
                continue;
            }
            if let Some(k) = want_kind
                && self.kinds[i] != k
            {
                continue;
            }
            if let Some(l) = want_lang
                && self.langs[i] != l
            {
                continue;
            }

            let app_id = self.app_ids[i];
            if let Some(blocked) = &blocked_apps
                && app_id != NONE_U16
                && blocked[usize::from(app_id)]
            {
                continue;
            }
            if let Some(allowed) = &app_match
                && (app_id == NONE_U16 || !allowed[usize::from(app_id)])
            {
                continue;
            }

            let site_id = self.site_ids[i];
            if let Some(allowed) = &site_match
                && (site_id == NONE_U16 || !allowed[usize::from(site_id)])
            {
                continue;
            }

            let device_id = self.device_ids[i];
            if let Some(allowed) = &device_match
                && (device_id == NONE_U16 || !allowed[usize::from(device_id)])
            {
                continue;
            }

            if has_pos_or_neg_mask {
                let eff_mask = if has_ctx {
                    self.char_mask[i] | self.ctx_char_mask[i]
                } else {
                    self.char_mask[i]
                };
                if neg_exact_mask != 0 && (eff_mask & neg_exact_mask) != 0 {
                    continue;
                }
                if pos_req_mask != 0 && (eff_mask & pos_req_mask) != pos_req_mask {
                    continue;
                }
            }

            let mut matched_text_hay: &[u8] = &[];

            if needs_text_scan {
                let (text_hay, ctx_hay): (&[u8], &[u8]) = if let Some(ct) = active_narrow_texts {
                    let (off, len) = ct.spans[pos];
                    let t_hay = if off == HOT_SPAN_SENTINEL {
                        let r = self.text_refs[i];
                        slice_checked(&self.hot_arena, r.offset, r.len)
                    } else {
                        slice_checked(&ct.data, off, len)
                    };
                    let c_hay = if has_ctx {
                        let (coff, clen) = self.ctx_spans[i];
                        if clen > 0 {
                            slice_checked(&self.ctx_arena, coff, clen)
                        } else {
                            &[]
                        }
                    } else {
                        &[]
                    };
                    (t_hay, c_hay)
                } else {
                    let r = self.text_refs[i];
                    let t_hay: &[u8] = if r.block_id == HOT_BLOCK {
                        slice_checked(&self.hot_arena, r.offset, r.len)
                    } else {
                        let b_idx = r.block_id as usize;
                        if block_state[b_idx] == BLOCK_REJECTED {
                            continue;
                        }
                        if block_state[b_idx] == BLOCK_UNKNOWN {
                            let block = self.cold_blocks[b_idx];
                            let check_ctx_in_cold = has_ctx && self.cold_has_ctx;
                            if !check_ctx_in_cold {
                                if pos_req_mask != 0
                                    && (block.char_mask & pos_req_mask) != pos_req_mask
                                {
                                    block_state[b_idx] = BLOCK_REJECTED;
                                    continue;
                                }
                                if self.trigram_words > 0 {
                                    let word = b_idx / 64;
                                    let bit = 1u64 << (b_idx & 63);
                                    let mut rejected = false;
                                    for (p_slot, buckets) in pos_trigrams.iter().enumerate() {
                                        if buckets.is_empty() {
                                            continue;
                                        }
                                        if !pos_app_bloom.is_empty()
                                            && (block.app_mask & pos_app_bloom[p_slot]) != 0
                                        {
                                            continue;
                                        }
                                        if buckets.iter().any(|&bucket| {
                                            (self.trigram_bits[bucket * self.trigram_words + word]
                                                & bit)
                                                == 0
                                        }) {
                                            rejected = true;
                                            break;
                                        }
                                    }
                                    if rejected {
                                        block_state[b_idx] = BLOCK_REJECTED;
                                        continue;
                                    }
                                }
                            }

                            if decompressor.is_none() {
                                decompressor = zstd::bulk::Decompressor::new().ok();
                            }
                            if decompress_block(
                                &self.cold_data,
                                &self.cold_blocks,
                                r.block_id,
                                decompressor.as_mut(),
                                &mut scratch,
                            ) {
                                loaded_block = r.block_id;
                            } else {
                                scratch.clear();
                                loaded_block = HOT_BLOCK;
                            }

                            // Whole-block SIMD rejection eliminates false-positive blocks in one pass.
                            if !check_ctx_in_cold {
                                let mut rejected = false;
                                for (p_slot, finder) in pos_finders.iter().enumerate() {
                                    if !pos_app_bloom.is_empty()
                                        && (block.app_mask & pos_app_bloom[p_slot]) != 0
                                    {
                                        continue;
                                    }
                                    if finder.find(&scratch).is_none() {
                                        rejected = true;
                                        break;
                                    }
                                }
                                if rejected {
                                    block_state[b_idx] = BLOCK_REJECTED;
                                    continue;
                                }
                            }
                            block_state[b_idx] = BLOCK_LOADED;
                        } else if loaded_block != r.block_id {
                            if decompressor.is_none() {
                                decompressor = zstd::bulk::Decompressor::new().ok();
                            }
                            if decompress_block(
                                &self.cold_data,
                                &self.cold_blocks,
                                r.block_id,
                                decompressor.as_mut(),
                                &mut scratch,
                            ) {
                                loaded_block = r.block_id;
                            } else {
                                scratch.clear();
                                loaded_block = HOT_BLOCK;
                            }
                        }
                        slice_checked(&scratch, r.offset, r.len)
                    };

                    let c_hay: &[u8] = if has_ctx {
                        let (coff, clen) = self.ctx_spans[i];
                        if clen > 0 {
                            slice_checked(&self.ctx_arena, coff, clen)
                        } else {
                            &[]
                        }
                    } else {
                        &[]
                    };
                    (t_hay, c_hay)
                };

                let has_app_name = (flags & FLAG_INDEX_APP_NAME) != 0 && app_id != NONE_U16;
                let app_idx = usize::from(app_id);

                if neg_finders.iter().enumerate().any(|(slot, f)| {
                    (has_app_name && neg_app_match[slot][app_idx])
                        || f.find(text_hay).is_some()
                        || (!ctx_hay.is_empty() && f.find(ctx_hay).is_some())
                }) {
                    continue;
                }
                if pos_finders.iter().enumerate().any(|(slot, f)| {
                    !(has_app_name && pos_app_match[slot][app_idx])
                        && f.find(text_hay).is_none()
                        && (ctx_hay.is_empty() || f.find(ctx_hay).is_none())
                }) {
                    continue;
                }
                matched_text_hay = text_hay;
            }

            if capture_texts {
                let is_hot = self.text_refs[i].block_id == HOT_BLOCK;
                let added = if is_hot { 0 } else { matched_text_hay.len() };
                let next_bytes = cap_data.len().saturating_add(added);
                if matched_rows.len() >= MAX_CACHED_TEXT_ROWS || next_bytes > MAX_CACHED_TEXT_BYTES
                {
                    capture_texts = false;
                    cap_data = Vec::new();
                    cap_spans = Vec::new();
                } else if is_hot {
                    cap_spans.push((HOT_SPAN_SENTINEL, 0));
                } else {
                    let off = u32::try_from(cap_data.len()).unwrap_or(u32::MAX);
                    cap_data.extend_from_slice(matched_text_hay);
                    let len = u32::try_from(matched_text_hay.len()).unwrap_or(u32::MAX);
                    cap_spans.push((off, len));
                }
            }

            matched_rows.push(i as u32);
            out.total_matches += 1;
            let ts = self.updated_at_ms[i];
            out.newest_ms = Some(out.newest_ms.map_or(ts, |cur| cur.max(ts)));
            out.oldest_ms = Some(out.oldest_ms.map_or(ts, |cur| cur.min(ts)));
            if (flags & FLAG_SAVED) != 0 {
                out.saved_count += 1;
            }
            if options.include_facets {
                if app_id != NONE_U16 {
                    app_counts[usize::from(app_id)] += 1;
                }
                if site_id != NONE_U16 {
                    site_counts[usize::from(site_id)] += 1;
                }
                let lang = self.langs[i];
                if usize::from(lang) < lang_counts.len() {
                    lang_counts[usize::from(lang)] += 1;
                }
                if device_id != NONE_U16 {
                    device_counts[usize::from(device_id)] += 1;
                }
            }
            if options.include_day_histogram {
                let day = day_of(ts);
                record_day(day, dense_base, &mut dense_days, &mut sparse_days);
            }

            if out.ids.len() < limit {
                if skipped < offset {
                    skipped += 1;
                } else {
                    out.ids.push(self.ids[i]);
                    out.recencies_ms.push(ts);
                }
            }
        }

        if let Some(d) = decompressor
            && let Ok(mut pool) = self.decompress_pool.lock()
            && pool.is_none()
        {
            scratch.clear();
            *pool = Some((d, scratch));
        }

        let cached_texts = if capture_texts && !cap_data.is_empty() && !matched_rows.is_empty() {
            cap_data.shrink_to_fit();
            cap_spans.shrink_to_fit();
            Some(Arc::new(CachedMatchedTexts {
                data: cap_data,
                spans: cap_spans,
            }))
        } else {
            None
        };

        self.store_cache(CachedSearch {
            generation: self.generation,
            sig,
            matched_rows: Arc::from(matched_rows),
            texts: cached_texts,
            oldest_ms: out.oldest_ms,
            newest_ms: out.newest_ms,
            saved_count: out.saved_count,
        });

        self.finish_aggregations(
            &mut out,
            options,
            &app_counts,
            &site_counts,
            &lang_counts,
            &device_counts,
            dense_base,
            &dense_days,
            sparse_days,
        );
        out
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal aggregation tail avoids allocating an extra parameter struct"
    )]
    fn finish_aggregations(
        &self,
        out: &mut MemSearchResult,
        options: SearchOptions,
        app_counts: &[u32],
        site_counts: &[u32],
        lang_counts: &[u32; 17],
        device_counts: &[u32],
        dense_base: u32,
        dense_days: &[u16],
        sparse_days: BTreeMap<u32, u16>,
    ) {
        if options.include_facets {
            out.top_apps = top_string_counts(app_counts, &self.app_display);
            out.top_sites = top_string_counts(site_counts, &self.sites);
            out.top_devices = top_string_counts(device_counts, &self.device_display);

            let mut langs_vec: Vec<(CodeLanguage, usize)> = lang_counts
                .iter()
                .copied()
                .enumerate()
                .filter_map(|(idx, count)| {
                    if count > 0 {
                        decode_lang(idx as u8).map(|l| (l, count as usize))
                    } else {
                        None
                    }
                })
                .collect();
            langs_vec.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.as_str().cmp(b.0.as_str())));
            langs_vec.truncate(MAX_FACET_ITEMS);
            out.top_langs = langs_vec;
        }

        if options.include_day_histogram {
            if !dense_days.is_empty() {
                let mut hist: Vec<(u32, u16)> = Vec::new();
                for (offset, &count) in dense_days.iter().enumerate() {
                    if count > 0 {
                        hist.push((dense_base + offset as u32, count));
                    }
                }
                if !sparse_days.is_empty() {
                    hist.extend(sparse_days);
                    hist.sort_unstable_by_key(|&(day, _)| day);
                }
                out.day_histogram = hist;
            } else {
                out.day_histogram = sparse_days.into_iter().collect();
            }
        }
    }

    fn lookup_cache(&self, sig: &QuerySignature) -> CacheHit {
        let Ok(mut guard) = self.cache.lock() else {
            return CacheHit::Miss;
        };
        guard.retain(|entry| entry.generation == self.generation);
        if let Some(pos) = guard.iter().position(|entry| entry.sig == *sig) {
            let hit = guard.remove(pos);
            let ret = hit.clone();
            guard.push(hit);
            return CacheHit::Exact(Box::new(ret));
        }
        let mut best_idx: Option<usize> = None;
        let mut best_len = usize::MAX;
        for (i, entry) in guard.iter().enumerate() {
            if sig.narrows(&entry.sig) {
                let len = entry.matched_rows.len();
                let has_texts = entry.texts.is_some();
                let better = match best_idx {
                    None => true,
                    Some(cur) => {
                        len < best_len
                            || (len == best_len && has_texts && guard[cur].texts.is_none())
                    }
                };
                if better {
                    best_len = len;
                    best_idx = Some(i);
                }
            }
        }
        best_idx.map_or(CacheHit::Miss, |idx| {
            let entry = &guard[idx];
            CacheHit::Narrow(Arc::clone(&entry.matched_rows), entry.texts.clone())
        })
    }

    fn store_cache(&self, entry: CachedSearch) {
        let Ok(mut guard) = self.cache.lock() else {
            return;
        };
        guard
            .retain(|existing| existing.generation == self.generation && existing.sig != entry.sig);
        while guard.len() >= MAX_CACHE_ENTRIES {
            // Preserve the unfiltered baseline entry when possible so clearing the search bar
            // stays instantaneous.
            let evict_idx = guard
                .iter()
                .position(|e| !e.sig.is_unfiltered())
                .unwrap_or(0);
            guard.remove(evict_idx);
        }
        guard.push(entry);
    }

    fn bump_generation(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        if let Ok(mut guard) = self.cache.lock() {
            guard.clear();
        }
    }

    fn reserve_columns(&mut self, cap: usize) {
        self.recency.reserve(cap);
        self.updated_at_ms.reserve(cap);
        self.ids.reserve(cap);
        self.kinds.reserve(cap);
        self.langs.reserve(cap);
        self.flags.reserve(cap);
        self.app_ids.reserve(cap);
        self.site_ids.reserve(cap);
        self.device_ids.reserve(cap);
        self.text_refs.reserve(cap);
        self.char_mask.reserve(cap);
    }

    fn shrink_all(&mut self) {
        self.hot_arena.shrink_to_fit();
        self.cold_data.shrink_to_fit();
        self.cold_blocks.shrink_to_fit();
        self.trigram_bits.shrink_to_fit();
        self.ctx_arena.shrink_to_fit();
        self.recency.shrink_to_fit();
        self.updated_at_ms.shrink_to_fit();
        self.ids.shrink_to_fit();
        self.kinds.shrink_to_fit();
        self.langs.shrink_to_fit();
        self.flags.shrink_to_fit();
        self.app_ids.shrink_to_fit();
        self.site_ids.shrink_to_fit();
        self.device_ids.shrink_to_fit();
        self.text_refs.shrink_to_fit();
        self.ctx_spans.shrink_to_fit();
        self.char_mask.shrink_to_fit();
        self.ctx_char_mask.shrink_to_fit();
        self.apps.shrink_to_fit();
        self.app_searchable_name.shrink_to_fit();
        self.app_char_masks.shrink_to_fit();
        self.app_display.shrink_to_fit();
        self.app_lookup.shrink_to_fit();
        self.sites.shrink_to_fit();
        self.site_lookup.shrink_to_fit();
        self.devices.shrink_to_fit();
        self.device_display.shrink_to_fit();
        self.device_lookup.shrink_to_fit();
    }

    fn intern_app(&mut self, bundle_id: &str, name: &str) -> u16 {
        let bundle_folded = fold_for_search(bundle_id);
        if let Some(&id) = self.app_lookup.get(&bundle_folded) {
            return id;
        }
        let Ok(id) = u16::try_from(self.apps.len()) else {
            return NONE_U16;
        };
        if id == NONE_U16 {
            return NONE_U16;
        }
        let display = if name.is_empty() { bundle_id } else { name };
        let searchable_name = if name.is_empty() {
            String::new()
        } else {
            fold_for_search(name)
        };
        let name_mask = compute_char_mask(searchable_name.as_bytes());
        self.apps
            .push((fold_for_search(display), bundle_folded.clone()));
        self.app_searchable_name.push(searchable_name);
        self.app_char_masks.push(name_mask);
        self.app_display.push(display.to_owned());
        self.app_lookup.insert(bundle_folded, id);
        id
    }

    fn intern_site(&mut self, site: &str) -> u16 {
        let folded = site.to_ascii_lowercase();
        if let Some(&id) = self.site_lookup.get(&folded) {
            return id;
        }
        let Ok(id) = u16::try_from(self.sites.len()) else {
            return NONE_U16;
        };
        if id == NONE_U16 {
            return NONE_U16;
        }
        self.sites.push(folded.clone());
        self.site_lookup.insert(folded, id);
        id
    }

    fn intern_device(&mut self, device_id: &str, peer_name: Option<&str>) -> u16 {
        let key = fold_for_search(device_id);
        if let Some(&id) = self.device_lookup.get(&key) {
            return id;
        }
        let Ok(id) = u16::try_from(self.devices.len()) else {
            return NONE_U16;
        };
        if id == NONE_U16 {
            return NONE_U16;
        }
        let searchable = match peer_name {
            Some(name) if !name.is_empty() => format!("{key}\n{}", fold_for_search(name)),
            _ => key.clone(),
        };
        let display = peer_name
            .filter(|n| !n.is_empty())
            .unwrap_or(device_id)
            .to_owned();
        self.devices.push(searchable);
        self.device_display.push(display);
        self.device_lookup.insert(key, id);
        id
    }
}

impl ShelfStore {
    /// Builds an in-memory columnar [`MemIndex`] for all active (non-deleted) items with pre-sized
    /// columns, deduplicated app names, hot uncompressed storage, and Zstd-compressed cold blocks.
    pub fn build_mem_index(&self) -> Result<MemIndex, StoreError> {
        let (total_count, total_text_est): (usize, usize) = self.conn.query_row(
            "SELECT COUNT(*),
                    COALESCE(SUM(COALESCE(LENGTH(title), 0) + LENGTH(search_text)), 0)
             FROM items
             WHERE deleted_at_ms IS NULL AND recency IS NOT NULL",
            [],
            |r| {
                let count = usize::try_from(r.get::<_, i64>(0)?).unwrap_or(0);
                let text_est = usize::try_from(r.get::<_, i64>(1)?).unwrap_or(0);
                Ok((count, text_est))
            },
        )?;

        if total_count == 0 {
            return Ok(MemIndex::new());
        }

        let mut peer_names: HashMap<String, String> = HashMap::new();
        {
            let mut stmt = self
                .conn
                .prepare("SELECT endpoint_id, name FROM sync_peers")?;
            let rows = stmt.query_map([], |r| Ok((lossy_text(r, 0)?, lossy_text(r, 1)?)))?;
            for row in rows {
                let (endpoint, name) = row?;
                peer_names.insert(endpoint, name);
            }
        }

        let mut blob_ref_counts: HashMap<i64, usize> = HashMap::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT item_seq, count(*) FROM blob_refs WHERE role = 0 GROUP BY item_seq",
            )?;
            let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?;
            for row in rows {
                let (seq, count) = row?;
                blob_ref_counts.insert(seq, usize::try_from(count).unwrap_or(0));
            }
        }

        let mut fetched_files: HashSet<String> = HashSet::new();
        {
            let mut stmt = self
                .conn
                .prepare("SELECT DISTINCT item_id FROM fetched_files")?;
            let rows = stmt.query_map([], |r| lossy_text(r, 0))?;
            for row in rows {
                fetched_files.insert(row?);
            }
        }

        let mut idx = MemIndex::new();
        idx.reserve_columns(total_count);

        let avg_len = total_text_est / total_count.max(1);
        let hot_count = total_count.min(HOT_CLIPS);
        let cold_count = total_count.saturating_sub(HOT_CLIPS);
        idx.hot_arena
            .reserve((hot_count.saturating_mul(avg_len + 2)).min(total_text_est + hot_count * 2));
        if cold_count > 0 {
            let cold_est = cold_count.saturating_mul(avg_len + 2);
            idx.cold_data.reserve(cold_est / 3);
        }

        let expected_blocks = cold_count.div_ceil(COLD_BLOCK_SIZE);
        let mut builder = ColdBlockBuilder::new(expected_blocks);
        if expected_blocks > 0 {
            idx.cold_blocks.reserve(expected_blocks);
            idx.trigram_bits = vec![0u64; TRIGRAM_BUCKETS * builder.trigram_words];
            idx.trigram_words = builder.trigram_words;
        }

        let mut min_day = u32::MAX;
        let mut max_day = 0u32;
        let mut scratch_app = Vec::<u8>::with_capacity(64);

        let mut stmt = self.conn.prepare(
            "SELECT i.seq, i.id, i.recency, i.updated_at_ms, i.kind, i.lang, i.is_saved,
                    i.is_local_only, i.source_bundle_id, a.name, i.site, i.origin_device,
                    i.title, i.search_text, i.received, i.representations_json, i.actor_kind
             FROM items i
             LEFT JOIN apps a ON a.bundle_id = i.source_bundle_id
             WHERE i.deleted_at_ms IS NULL AND i.recency IS NOT NULL
             ORDER BY i.recency DESC",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let seq: i64 = r.get(0)?;
            let id_str = borrowed_text(r, 1)?;
            let recency: i64 = r.get(2)?;
            let updated_at_ms = u64::try_from(r.get::<_, i64>(3)?).unwrap_or(0);
            let kind_str = borrowed_text(r, 4)?;
            let lang_str = borrowed_opt_text(r, 5)?;
            let is_saved: bool = r.get::<_, i64>(6)? != 0;
            let is_local_only: bool = r.get::<_, i64>(7)? != 0;
            let bundle_id = borrowed_opt_text(r, 8)?;
            let app_name = borrowed_opt_text(r, 9)?;
            let site = borrowed_opt_text(r, 10)?;
            let origin_device = borrowed_text(r, 11)?;
            let title = borrowed_opt_text(r, 12)?;
            let search_text = borrowed_text(r, 13)?;
            let received: bool = r.get::<_, i64>(14)? != 0;
            let reps_json = borrowed_text(r, 15)?;
            let actor_kind = borrowed_opt_text(r, 16)?;

            let id = crate::db::item_id_or_digest(&id_str);
            let kind = ContentKind::from_str(&kind_str).map_or(NONE_U8, encode_kind);
            let lang = lang_str
                .as_deref()
                .and_then(|l| CodeLanguage::from_str(l).ok())
                .map_or(NONE_U8, encode_lang);

            let ref_count = blob_ref_counts.get(&seq).copied().unwrap_or(0);
            let is_away = if received
                && kind_str.as_ref() == "file"
                && !fetched_files.contains(id_str.as_ref())
            {
                true
            } else if reps_json.as_ref() != "[]" && !reps_json.is_empty() {
                let rep_count = reps_json.matches("\"uti\"").count();
                let source_url_count = reps_json.matches("\"org.chromium.source-url\"").count();
                ref_count < rep_count.saturating_sub(source_url_count)
            } else {
                false
            };

            let source_name = app_name.as_deref().unwrap_or("");
            let app_id = bundle_id
                .as_deref()
                .map_or(NONE_U16, |bundle| idx.intern_app(bundle, source_name));
            let site_id = site.as_deref().map_or(NONE_U16, |s| idx.intern_site(s));
            let peer_name = peer_names.get(origin_device.as_ref()).map(String::as_str);
            let device_id = idx.intern_device(&origin_device, peer_name);

            let mut flags = 0u8;
            if is_saved {
                flags |= FLAG_SAVED;
            }
            if is_local_only {
                flags |= FLAG_LOCAL_ONLY;
            }
            if actor_kind.as_deref() == Some("agent")
                || bundle_id
                    .as_deref()
                    .is_some_and(|b| b.len() >= 6 && b[..6].eq_ignore_ascii_case("agent."))
            {
                flags |= FLAG_AGENT;
            }
            if site.is_some() {
                flags |= FLAG_HAS_PAGE;
            }
            if is_away {
                flags |= FLAG_AWAY;
            }
            if received {
                flags |= FLAG_RECEIVED;
            }

            let inline_source_name = if app_id != NONE_U16 && !source_name.is_empty() {
                scratch_app.clear();
                append_folded_for_search(source_name, &mut scratch_app);
                if idx.app_searchable_name[usize::from(app_id)].as_bytes() == scratch_app.as_slice()
                {
                    flags |= FLAG_INDEX_APP_NAME;
                    None
                } else {
                    std::str::from_utf8(&scratch_app).ok()
                }
            } else {
                None
            };

            let row_idx = idx.ids.len();
            idx.recency.push(recency);
            idx.updated_at_ms.push(updated_at_ms);
            idx.ids.push(id);
            idx.kinds.push(kind);
            idx.langs.push(lang);
            idx.flags.push(flags);
            idx.app_ids.push(app_id);
            idx.site_ids.push(site_id);
            idx.device_ids.push(device_id);
            idx.text_refs.push(RowTextRef::default());

            let row_mask = if row_idx < HOT_CLIPS {
                let start = u32::try_from(idx.hot_arena.len()).unwrap_or(u32::MAX);
                append_folded_parts(
                    &mut idx.hot_arena,
                    title.as_deref(),
                    &search_text,
                    inline_source_name,
                );
                let end = u32::try_from(idx.hot_arena.len()).unwrap_or(u32::MAX);
                let len = end.saturating_sub(start);
                idx.text_refs[row_idx] = RowTextRef {
                    block_id: HOT_BLOCK,
                    offset: start,
                    len,
                };
                let mut mask = compute_char_mask(&idx.hot_arena[start as usize..end as usize]);
                if (flags & FLAG_INDEX_APP_NAME) != 0 && app_id != NONE_U16 {
                    mask |= idx.app_char_masks[usize::from(app_id)];
                }
                mask
            } else {
                builder.push_row(
                    &mut idx,
                    row_idx,
                    (title.as_deref(), &search_text, inline_source_name),
                    flags,
                    app_id,
                )
            };
            idx.char_mask.push(row_mask);

            let d = day_of(updated_at_ms);
            min_day = min_day.min(d);
            max_day = max_day.max(d);
        }

        builder.flush(&mut idx);
        if !idx.ids.is_empty() {
            idx.min_day = min_day;
            idx.max_day = max_day;
        }
        idx.shrink_all();
        Ok(idx)
    }
}

/// Returns merged, valid UTF-8 byte ranges in `text` matching any query term (case- and
/// diacritic-insensitive) for UI match highlighting.
#[must_use]
pub fn highlight_ranges(text: &str, terms: &[String]) -> Vec<Range<usize>> {
    if text.is_empty() || terms.is_empty() {
        return Vec::new();
    }
    let folded_terms: Vec<String> = terms
        .iter()
        .map(|t| fold_for_search(t.trim()))
        .filter(|t| !t.is_empty())
        .collect();
    if folded_terms.is_empty() {
        return Vec::new();
    }

    let (folded, starts, ends) = fold_with_offsets(text);
    let hay = folded.as_bytes();
    let mut raw: Vec<Range<usize>> = Vec::new();
    for term in &folded_terms {
        let needle = term.as_bytes();
        let finder = Finder::new(needle);
        for pos in finder.find_iter(hay) {
            let end_pos = pos + needle.len();
            if end_pos > 0 && end_pos <= ends.len() {
                raw.push(starts[pos]..ends[end_pos - 1]);
            }
        }
    }
    if raw.len() <= 1 {
        return raw;
    }
    raw.sort_unstable_by_key(|r| (r.start, r.end));
    let mut merged = Vec::with_capacity(raw.len());
    let mut current = raw[0].clone();
    for next in raw.into_iter().skip(1) {
        if next.start <= current.end {
            current.end = current.end.max(next.end);
        } else {
            merged.push(current);
            current = next;
        }
    }
    merged.push(current);
    merged
}

fn fold_with_offsets(text: &str) -> (String, Vec<usize>, Vec<usize>) {
    if text.is_ascii() {
        let folded = text.to_ascii_lowercase();
        let starts: Vec<usize> = (0..text.len()).collect();
        let ends: Vec<usize> = (1..=text.len()).collect();
        return (folded, starts, ends);
    }
    let mut folded = String::with_capacity(text.len());
    let mut starts = Vec::with_capacity(text.len());
    let mut ends = Vec::with_capacity(text.len());
    for (orig_start, ch) in text.char_indices() {
        let orig_end = orig_start + ch.len_utf8();
        if ('\u{0300}'..='\u{036f}').contains(&ch) {
            // Attach combining marks to the preceding folded character span so highlights never
            // split a decomposed grapheme or produce invalid boundaries.
            if let Some(last_end) = ends.last_mut() {
                *last_end = orig_end;
            }
            continue;
        }
        let mut buf = [0u8; 4];
        let s = ch.encode_utf8(&mut buf);
        let piece = fold_for_search(s);
        let piece_len = piece.len();
        folded.push_str(&piece);
        for _ in 0..piece_len {
            starts.push(orig_start);
            ends.push(orig_end);
        }
    }
    (folded, starts, ends)
}

fn borrowed_text<'a>(row: &'a rusqlite::Row<'_>, col: usize) -> rusqlite::Result<Cow<'a, str>> {
    match row.get_ref(col)? {
        rusqlite::types::ValueRef::Text(bytes) | rusqlite::types::ValueRef::Blob(bytes) => {
            Ok(String::from_utf8_lossy(bytes))
        }
        rusqlite::types::ValueRef::Null => Ok(Cow::Borrowed("")),
        other => Err(rusqlite::Error::FromSqlConversionFailure(
            col,
            other.data_type(),
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "expected text column",
            )),
        )),
    }
}

fn borrowed_opt_text<'a>(
    row: &'a rusqlite::Row<'_>,
    col: usize,
) -> rusqlite::Result<Option<Cow<'a, str>>> {
    match row.get_ref(col)? {
        rusqlite::types::ValueRef::Null => Ok(None),
        rusqlite::types::ValueRef::Text(bytes) | rusqlite::types::ValueRef::Blob(bytes) => {
            Ok(Some(String::from_utf8_lossy(bytes)))
        }
        other => Err(rusqlite::Error::FromSqlConversionFailure(
            col,
            other.data_type(),
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "expected optional text column",
            )),
        )),
    }
}

fn append_folded_parts(
    dst: &mut Vec<u8>,
    title: Option<&str>,
    search_text: &str,
    inline_source_name: Option<&str>,
) {
    if let Some(t) = title
        && !t.is_empty()
    {
        append_folded_for_search(t, dst);
        dst.push(b'\n');
    }
    if !search_text.is_empty() {
        append_folded_for_search(search_text, dst);
        if inline_source_name.is_some() {
            dst.push(b'\n');
        }
    }
    if let Some(name) = inline_source_name
        && !name.is_empty()
    {
        dst.extend_from_slice(name.as_bytes());
    }
}

fn append_folded_ctx(arena: &mut Vec<u8>, ctx: &SourceContext) -> (u32, u32) {
    let start = u32::try_from(arena.len()).unwrap_or(u32::MAX);
    for field in [
        ctx.window_title.as_deref(),
        ctx.document_path.as_deref(),
        ctx.git_repo.as_deref(),
        ctx.git_branch.as_deref(),
        ctx.page_title.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        if !field.is_empty() {
            append_folded_for_search(field, arena);
            arena.push(b'\n');
        }
    }
    let len = u32::try_from(arena.len())
        .unwrap_or(u32::MAX)
        .saturating_sub(start);
    (start, len)
}

#[inline]
fn slice_checked(buf: &[u8], offset: u32, len: u32) -> &[u8] {
    let start = offset as usize;
    let end = start.saturating_add(len as usize).min(buf.len());
    if start >= end { &[] } else { &buf[start..end] }
}

fn decompress_block(
    cold_data: &[u8],
    cold_blocks: &[ColdBlock],
    block_id: u32,
    decompressor: Option<&mut zstd::bulk::Decompressor<'_>>,
    scratch: &mut Vec<u8>,
) -> bool {
    let Some(&block) = cold_blocks.get(block_id as usize) else {
        return false;
    };
    let raw_len = block.uncompressed_len as usize;
    scratch.clear();
    if raw_len == 0 {
        return true;
    }
    let src = slice_checked(cold_data, block.data_offset, block.data_len);
    if !block.is_compressed {
        scratch.extend_from_slice(src);
        return scratch.len() == raw_len;
    }
    let Some(dec) = decompressor else {
        return false;
    };
    scratch.reserve(raw_len);
    dec.decompress_to_buffer(src, scratch).is_ok()
}

#[inline]
fn record_day(
    day: u32,
    dense_base: u32,
    dense_days: &mut [u16],
    sparse_days: &mut BTreeMap<u32, u16>,
) {
    if !dense_days.is_empty() && day >= dense_base {
        let idx = (day - dense_base) as usize;
        if let Some(slot) = dense_days.get_mut(idx) {
            *slot = slot.saturating_add(1);
            return;
        }
    }
    let slot = sparse_days.entry(day).or_insert(0);
    *slot = slot.saturating_add(1);
}

fn top_string_counts(counts: &[u32], labels: &[String]) -> Vec<(String, usize)> {
    let mut pairs: Vec<(usize, u32)> = counts
        .iter()
        .copied()
        .enumerate()
        .filter(|&(_, c)| c > 0)
        .collect();
    pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| labels[a.0].cmp(&labels[b.0])));
    pairs.truncate(MAX_FACET_ITEMS);
    pairs
        .into_iter()
        .map(|(i, c)| (labels[i].clone(), c as usize))
        .collect()
}

fn vec_string_bytes(v: &Vec<String>) -> usize {
    v.capacity() * size_of::<String>() + v.iter().map(String::capacity).sum::<usize>()
}

fn map_str_u16_bytes(m: &HashMap<String, u16>) -> usize {
    m.capacity() * (size_of::<String>() + size_of::<u16>() + 1)
        + m.keys().map(String::capacity).sum::<usize>()
}

const fn encode_kind(kind: ContentKind) -> u8 {
    match kind {
        ContentKind::Text => 0,
        ContentKind::Code => 1,
        ContentKind::Link => 2,
        ContentKind::Image => 3,
        ContentKind::File => 4,
        ContentKind::Colour => 5,
    }
}

const fn encode_lang(lang: CodeLanguage) -> u8 {
    match lang {
        CodeLanguage::Rust => 0,
        CodeLanguage::TypeScript => 1,
        CodeLanguage::JavaScript => 2,
        CodeLanguage::Python => 3,
        CodeLanguage::Swift => 4,
        CodeLanguage::Go => 5,
        CodeLanguage::Sql => 6,
        CodeLanguage::Json => 7,
        CodeLanguage::Yaml => 8,
        CodeLanguage::Toml => 9,
        CodeLanguage::Shell => 10,
        CodeLanguage::Diff => 11,
        CodeLanguage::Html => 12,
        CodeLanguage::Css => 13,
        CodeLanguage::Markdown => 14,
        CodeLanguage::StackTrace => 15,
        CodeLanguage::Generic => 16,
    }
}

const fn decode_lang(code: u8) -> Option<CodeLanguage> {
    match code {
        0 => Some(CodeLanguage::Rust),
        1 => Some(CodeLanguage::TypeScript),
        2 => Some(CodeLanguage::JavaScript),
        3 => Some(CodeLanguage::Python),
        4 => Some(CodeLanguage::Swift),
        5 => Some(CodeLanguage::Go),
        6 => Some(CodeLanguage::Sql),
        7 => Some(CodeLanguage::Json),
        8 => Some(CodeLanguage::Yaml),
        9 => Some(CodeLanguage::Toml),
        10 => Some(CodeLanguage::Shell),
        11 => Some(CodeLanguage::Diff),
        12 => Some(CodeLanguage::Html),
        13 => Some(CodeLanguage::Css),
        14 => Some(CodeLanguage::Markdown),
        15 => Some(CodeLanguage::StackTrace),
        16 => Some(CodeLanguage::Generic),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::IngestSourceApp;
    use crate::tests::{capture, capture_local_only, open, rep, text};
    use shelf_core::{Clock, FakeClock};
    use shelf_protocol::{ClipEvent, ClipEventKind, DeviceId, Hlc, SyncOp, SyncOpKind};

    fn app(bundle_id: &str, name: &str) -> IngestSourceApp {
        IngestSourceApp {
            bundle_id: bundle_id.into(),
            name: name.into(),
            accent_argb: None,
            icon_png: None,
        }
    }

    fn make_synthetic_item(
        i: u64,
        ms: u64,
        body: &str,
        source_app: Option<shelf_protocol::SourceAppMeta>,
        site_url: Option<&str>,
        is_saved: bool,
        is_local_only: bool,
    ) -> ClipItem {
        let cls = shelf_core::classify_text(body);
        ClipItem {
            id: ItemId::from_unix_ms(ms, (i as u128).to_be_bytes()[6..16].try_into().unwrap()),
            created_at_ms: ms,
            updated_at_ms: ms,
            origin_device: DeviceId::new(if i.is_multiple_of(7) {
                "linux-desk"
            } else {
                "mac"
            }),
            kind: cls.kind,
            details: cls.details,
            title: cls.title,
            preview_text: cls.preview_text,
            search_text: cls.search_text,
            content_hash: shelf_core::hash_bytes(body.as_bytes()),
            source_app,
            source_url: site_url.map(str::to_owned),
            representations: Vec::new(),
            is_saved,
            is_local_only,
            deleted_at_ms: None,
        }
    }

    #[test]
    fn mem_index_matches_sql_search_across_all_filters() {
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_586_000_000);
        let mut store = open(dir.path(), "macbook");

        let rust_code = "use std::collections::HashMap;\n\npub fn main() -> Result<(), Box<dyn std::error::Error>> {\n    let mut map = HashMap::new();\n    map.insert(\"k\", 42);\n    println!(\"{map:?}\");\n    Ok(())\n}\n";
        let py_code = "import os\n\ndef greet(name: str) -> str:\n    return f\"hello {name}\"\n\nif __name__ == \"__main__\":\n    print(greet(os.environ.get(\"USER\", \"world\")))\n";
        let zed = app("dev.zed.Zed", "Zed");
        let chrome = app("com.google.Chrome", "Chrome");
        let agent = app("agent.claude", "Claude");

        let c_rust = capture(&mut store, &[vec![text(rust_code)]], Some(&zed), &clock);
        clock.advance(86_400_000);
        let c_py = capture(&mut store, &[vec![text(py_code)]], Some(&zed), &clock);
        clock.advance(86_400_000);
        let c_web = capture(
            &mut store,
            &[vec![
                text("café latte notes"),
                rep("org.chromium.source-url", "https://gist.github.com/abc"),
            ]],
            Some(&chrome),
            &clock,
        );
        clock.advance(86_400_000);
        let c_agent = capture(
            &mut store,
            &[vec![text("agent generated draft")]],
            Some(&agent),
            &clock,
        );
        clock.advance(1_000);
        let c_local = capture_local_only(&mut store, "secret private note", &clock);
        store.set_saved(c_rust.id, true, &clock).unwrap();

        // Add a remote clip from another device whose blob is not present here.
        let mut remote_clip = c_web.clone();
        remote_clip.id = ItemId::from_unix_ms(clock.advance(1_000), [0xCC; 10]);
        remote_clip.origin_device = DeviceId::new("linux-desk");
        remote_clip.updated_at_ms = clock.now_unix_ms();
        remote_clip.search_text = "remote unfetched clip".into();
        remote_clip.preview_text = "remote unfetched clip".into();
        remote_clip.source_url = None;
        let op = SyncOp {
            op_id: ItemId::from_unix_ms(clock.now_unix_ms(), [0xDD; 10]),
            hlc: Hlc::new(clock.now_unix_ms(), 0, DeviceId::new("linux-desk")),
            item_id: remote_clip.id,
            kind: SyncOpKind::InsertItem {
                item: Box::new(remote_clip),
            },
        };
        store.apply_remote_sync_op(&op, &clock).unwrap();

        let idx = store.build_mem_index().unwrap();
        assert_eq!(idx.len(), 6);

        let queries = [
            "",
            "type:code",
            "lang:rust",
            "lang:python",
            "app:zed",
            "site:github.com",
            "has:page",
            "is:saved",
            "from:me",
            "is:me",
            "from:agent",
            "from:me is:other",
            "from:agent is:other",
            "from:me is:web",
            "from:me from:agent",
            "device:linux",
            "is:away",
            "cafe",
            "café",
            "\"agent generated\"",
            "type:code -python",
            "nonexistenttoken",
        ];
        for raw_q in queries {
            let q = ParsedQuery::parse(raw_q);
            let sql_ids: Vec<ItemId> = store
                .search(&q, 50, 0)
                .unwrap()
                .items
                .into_iter()
                .map(|i| i.id)
                .collect();
            let mem = idx.search(&q, None, 50, 0);
            assert_eq!(mem.ids, sql_ids, "parity mismatch for {raw_q:?}");
            assert_eq!(
                mem.total_matches,
                sql_ids.len(),
                "count mismatch for {raw_q:?}"
            );
        }
        assert_eq!(
            idx.search(&ParsedQuery::parse("lang:rust"), None, 10, 0)
                .ids,
            vec![c_rust.id]
        );
        assert_eq!(
            idx.search(&ParsedQuery::parse("lang:python"), None, 10, 0)
                .ids,
            vec![c_py.id]
        );

        // Agent policy excludes local-only and blocked bundles.
        let policy = AgentPolicy {
            blocked_bundles: ["com.google.chrome".to_owned()].into(),
            ..Default::default()
        };
        let q = ParsedQuery::default();
        let sql_agent: Vec<ItemId> = store
            .search_for_agent(&q, &policy, 50, 0)
            .unwrap()
            .items
            .into_iter()
            .map(|i| i.id)
            .collect();
        let mem_agent = idx.search(&q, Some(&policy), 50, 0);
        assert_eq!(mem_agent.ids, sql_agent);
        assert!(!mem_agent.ids.contains(&c_local.id));
        assert!(!mem_agent.ids.contains(&c_web.id));
        assert!(mem_agent.ids.contains(&c_agent.id));
        assert!(mem_agent.ids.contains(&c_py.id));

        // Facets and day histogram are populated.
        let all = idx.search(&ParsedQuery::default(), None, 50, 0);
        assert_eq!(all.saved_count, 1);
        assert!(all.oldest_ms <= all.newest_ms);
        assert!(!all.top_apps.is_empty());
        assert!(!all.top_sites.is_empty());
        assert!(!all.top_langs.is_empty());
        assert!(!all.top_devices.is_empty());
        assert!(!all.day_histogram.is_empty());

        // Context is searchable for user queries but never exposed under AgentPolicy.
        let mut idx_ctx = idx;
        let ctx = SourceContext {
            window_title: Some("secret-window-needle".into()),
            git_repo: Some("shelf".into()),
            git_branch: Some("main".into()),
            ..Default::default()
        };
        let c_rust_saved = store.get_item(c_rust.id).unwrap().unwrap();
        idx_ctx.upsert(
            &c_rust_saved,
            to_i64(c_rust_saved.updated_at_ms),
            Some(&ctx),
            false,
        );
        assert_eq!(
            idx_ctx
                .search(&ParsedQuery::parse("secret-window-needle"), None, 10, 0)
                .ids,
            vec![c_rust.id]
        );
        assert!(
            idx_ctx
                .search(
                    &ParsedQuery::parse("secret-window-needle"),
                    Some(&AgentPolicy::default()),
                    10,
                    0
                )
                .ids
                .is_empty()
        );

        // Incremental mutations: set_saved and remove.
        idx_ctx.set_saved(c_py.id, true);
        assert_eq!(
            idx_ctx
                .search(&ParsedQuery::parse("is:saved"), None, 10, 0)
                .total_matches,
            2
        );
        idx_ctx.remove(c_rust.id);
        assert_eq!(
            idx_ctx
                .search(&ParsedQuery::parse("is:saved"), None, 10, 0)
                .total_matches,
            1
        );

        // Also verify context + trail APIs clean up on erase.
        store.set_item_context(c_rust.id, &ctx).unwrap();
        assert_eq!(
            store.get_item_context(c_rust.id).unwrap(),
            Some(ctx.clone())
        );
        let batch = store.get_item_contexts(&[c_rust.id, c_py.id]).unwrap();
        assert_eq!(batch.len(), 1);
        assert_eq!(batch.get(&c_rust.id), Some(&ctx));

        store
            .record_event(&ClipEvent {
                at_ms: clock.now_unix_ms(),
                item_id: Some(c_rust.id),
                kind: ClipEventKind::Pasted,
                app_bundle_id: Some("dev.zed.Zed".into()),
                app_name: Some("Zed".into()),
                detail: None,
            })
            .unwrap();
        let trail = store.item_trail(c_rust.id).unwrap();
        assert_eq!(trail.paste_count, 1);
        assert_eq!(trail.recent_targets, vec!["Zed"]);
        assert_eq!(store.recent_events(10).unwrap().len(), 1);

        let report = store.erase_item(c_rust.id, &clock).unwrap();
        assert_eq!((report.erased, report.unfinished), (1, None));
        assert_eq!(store.get_item_context(c_rust.id).unwrap(), None);
        assert_eq!(store.item_trail(c_rust.id).unwrap().paste_count, 0);
        assert!(store.recent_events(10).unwrap().is_empty());
        store.clear_events().unwrap();
    }

    #[test]
    fn highlight_ranges_handles_ascii_diacritics_combining_and_overlaps() {
        let ranges = highlight_ranges("Café cafe\u{0301} COFFEE", &["cafe".into(), "af".into()]);
        assert_eq!(ranges.len(), 2);
        assert_eq!(&"Café cafe\u{0301} COFFEE"[ranges[0].clone()], "Café");
        assert_eq!(
            &"Café cafe\u{0301} COFFEE"[ranges[1].clone()],
            "cafe\u{0301}"
        );

        // Expansion: 'ß' folds to 'ss'.
        let german = "Straße und Strasse";
        let g_ranges = highlight_ranges(german, &["strasse".into()]);
        assert_eq!(g_ranges.len(), 2);
        assert_eq!(&german[g_ranges[0].clone()], "Straße");
        assert_eq!(&german[g_ranges[1].clone()], "Strasse");
    }

    #[test]
    fn source_filter_unions_and_quoted_app_match_sqlite() {
        use shelf_core::SourceFilter;

        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_586_000_000);
        let mut store = open(dir.path(), "macbook");

        let brave = app("com.brave.Browser", "Brave Browser");
        let agent = app("agent.claude", "Claude");

        let t0 = clock.now_unix_ms();
        let c_plain = capture(&mut store, &[vec![text("plain local clip")]], None, &clock);
        clock.advance(1_000);
        let c_web = capture(
            &mut store,
            &[vec![
                text("brave web clip"),
                rep("org.chromium.source-url", "https://example.com/docs"),
            ]],
            Some(&brave),
            &clock,
        );
        let t_after_web = clock.advance(1_000);
        let c_agent = capture(
            &mut store,
            &[vec![text("agent clip")]],
            Some(&agent),
            &clock,
        );
        clock.advance(1_000);
        let mut remote_clip = c_plain.clone();
        remote_clip.id = ItemId::from_unix_ms(clock.now_unix_ms(), [0xEE; 10]);
        remote_clip.origin_device = DeviceId::new("linux-desk");
        remote_clip.updated_at_ms = clock.now_unix_ms();
        remote_clip.search_text = "other device clip".into();
        remote_clip.preview_text = "other device clip".into();
        remote_clip.source_url = None;
        remote_clip.source_app = None;
        let op = SyncOp {
            op_id: ItemId::from_unix_ms(clock.now_unix_ms(), [0xEF; 10]),
            hlc: Hlc::new(clock.now_unix_ms(), 0, DeviceId::new("linux-desk")),
            item_id: remote_clip.id,
            kind: SyncOpKind::InsertItem {
                item: Box::new(remote_clip.clone()),
            },
        };
        store.apply_remote_sync_op(&op, &clock).unwrap();

        let idx = store.build_mem_index().unwrap();
        assert!(idx.has_other_device_clips());

        // Union of web OR agent (not empty intersection).
        let web_or_agent = ParsedQuery {
            sources: SourceFilter {
                web: true,
                agent: true,
                other_device: false,
            },
            ..Default::default()
        };
        let sql_wa: Vec<ItemId> = store
            .search(&web_or_agent, 50, 0)
            .unwrap()
            .items
            .into_iter()
            .map(|i| i.id)
            .collect();
        let mem_wa = idx.search(&web_or_agent, None, 50, 0).ids;
        assert_eq!(mem_wa, sql_wa);
        assert_eq!(mem_wa, vec![c_agent.id, c_web.id]);

        // Union of web OR agent OR other_device.
        let all_sources = ParsedQuery {
            sources: SourceFilter {
                web: true,
                agent: true,
                other_device: true,
            },
            ..Default::default()
        };
        let sql_all: Vec<ItemId> = store
            .search(&all_sources, 50, 0)
            .unwrap()
            .items
            .into_iter()
            .map(|i| i.id)
            .collect();
        let mem_all = idx.search(&all_sources, None, 50, 0).ids;
        assert_eq!(mem_all, sql_all);
        assert_eq!(mem_all, vec![remote_clip.id, c_agent.id, c_web.id]);
        assert!(!mem_all.contains(&c_plain.id));

        // Time AND (Web OR Agent OR OtherDevice).
        let timed = ParsedQuery {
            after_ms: Some(t_after_web),
            sources: all_sources.sources,
            ..Default::default()
        };
        assert!(t0 < t_after_web);
        let sql_timed: Vec<ItemId> = store
            .search(&timed, 50, 0)
            .unwrap()
            .items
            .into_iter()
            .map(|i| i.id)
            .collect();
        let mem_timed = idx.search(&timed, None, 50, 0).ids;
        assert_eq!(mem_timed, sql_timed);
        assert_eq!(mem_timed, vec![remote_clip.id, c_agent.id]);

        // Quoted app name with spaces matches cleanly in both MemIndex and SQLite.
        let app_q = ParsedQuery::parse(r#"app:"Brave Browser""#);
        assert_eq!(app_q.app.as_deref(), Some("brave browser"));
        let sql_app: Vec<ItemId> = store
            .search(&app_q, 50, 0)
            .unwrap()
            .items
            .into_iter()
            .map(|i| i.id)
            .collect();
        let mem_app = idx.search(&app_q, None, 50, 0).ids;
        assert_eq!(mem_app, sql_app);
        assert_eq!(mem_app, vec![c_web.id]);

        // Inline from:other / is:other matches received clips in both.
        for raw in ["from:other", "is:other"] {
            let q = ParsedQuery::parse(raw);
            let sql_ids: Vec<ItemId> = store
                .search(&q, 50, 0)
                .unwrap()
                .items
                .into_iter()
                .map(|i| i.id)
                .collect();
            let mem_ids = idx.search(&q, None, 50, 0).ids;
            assert_eq!(mem_ids, sql_ids, "parity mismatch for {raw}");
            assert_eq!(mem_ids, vec![remote_clip.id]);
        }

        // has_other_device_clips reflects upsert_with_origin and stays false without received clips.
        let mut inc = MemIndex::new();
        assert!(!inc.has_other_device_clips());
        inc.upsert(&c_plain, to_i64(c_plain.updated_at_ms), None, false);
        assert!(!inc.has_other_device_clips());
        inc.upsert_with_origin(
            &remote_clip,
            to_i64(remote_clip.updated_at_ms),
            None,
            true,
            true,
        );
        assert!(inc.has_other_device_clips());
    }

    #[test]
    fn hot_cold_zstd_parity_cache_narrowing_and_options() {
        let mut idx = MemIndex::new();
        let base_ms = 1_766_586_000_000u64;
        let total = 2_600u64;
        let mut expected_rows: Vec<(ItemId, u64)> = Vec::with_capacity(total as usize);

        let apps = [
            ("dev.zed.Zed", "Zed Editor"),
            ("com.google.Chrome", "Google Chrome"),
            ("agent.claude", "Claude Code"),
            ("com.apple.Terminal", "Terminal"),
        ];

        for i in (0..total).rev() {
            let ms = base_ms + i * 60_000;
            let (bundle, name) = apps[(i as usize) % apps.len()];
            let source_app = Some(shelf_protocol::SourceAppMeta {
                bundle_id: bundle.into(),
                name: name.into(),
                accent_argb: None,
                icon_hash: None,
            });
            let body = if i % 200 == 0 {
                format!(
                    "fn reconcile_invoice_{i}() -> usize {{ println!(\"café Straße needle {i}\"); {i} }}"
                )
            } else if i % 13 == 0 {
                format!("https://docs.example.com/guide/item-{i}?tab=perf zebra-token-{i}")
            } else if i % 25 == 0 {
                format!("Q4 summary note #{i} referencing quarterly target αβγ")
            } else {
                format!("ordinary clipboard entry number {i} with repeated prose and words")
            };
            let is_saved = i % 50 == 0;
            let is_local_only = i % 75 == 0;
            let site_url = if i % 13 == 0 {
                Some("https://docs.example.com/guide")
            } else {
                None
            };
            let item =
                make_synthetic_item(i, ms, &body, source_app, site_url, is_saved, is_local_only);
            expected_rows.push((item.id, ms));

            // Insert in descending recency order directly into hot arena, then compact into
            // hot + Zstd cold blocks.
            let app_id = idx.intern_app(bundle, name);
            let site_id = site_url
                .and_then(site_of)
                .map_or(NONE_U16, |s| idx.intern_site(&s));
            let device_id = idx.intern_device(item.origin_device.as_str(), None);
            let mut flags = FLAG_INDEX_APP_NAME;
            if is_saved {
                flags |= FLAG_SAVED;
            }
            if is_local_only {
                flags |= FLAG_LOCAL_ONLY;
            }
            if bundle.starts_with("agent.") {
                flags |= FLAG_AGENT;
            }
            if site_id != NONE_U16 {
                flags |= FLAG_HAS_PAGE;
            }
            let start = u32::try_from(idx.hot_arena.len()).unwrap();
            append_folded_parts(
                &mut idx.hot_arena,
                item.title.as_deref(),
                &item.search_text,
                None,
            );
            let end = u32::try_from(idx.hot_arena.len()).unwrap();
            let mask = compute_char_mask(&idx.hot_arena[start as usize..end as usize])
                | idx.app_char_masks[usize::from(app_id)];
            idx.recency.push(i64::MAX - (total - i) as i64);
            idx.updated_at_ms.push(ms);
            idx.ids.push(item.id);
            idx.kinds.push(encode_kind(item.kind));
            idx.langs.push(match &item.details {
                ItemDetails::Code(m) => encode_lang(m.language),
                _ => NONE_U8,
            });
            idx.flags.push(flags);
            idx.app_ids.push(app_id);
            idx.site_ids.push(site_id);
            idx.device_ids.push(device_id);
            idx.text_refs.push(RowTextRef {
                block_id: HOT_BLOCK,
                offset: start,
                len: end - start,
            });
            idx.char_mask.push(mask);
        }

        // Capture brute-force hot baseline before compacting into cold blocks.
        let test_queries = [
            "",
            "z",
            "q",
            "9",
            "ne",
            "nee",
            "need",
            "needle",
            "cafe",
            "strasse",
            "\"reconcile_invoice\"",
            "zed editor",
            "zed needle",
            "needle -200",
            "type:code",
            "type:code is:saved",
            "is:saved needle",
            "site:example.com zebra",
            "nonexistentxyz",
        ];
        let mut baseline: Vec<(&str, MemSearchResult)> = Vec::new();
        for &raw in &test_queries {
            let q = ParsedQuery::parse(raw);
            baseline.push((raw, idx.search(&q, None, 100, 0)));
        }

        idx.compact();
        assert!(
            idx.cold_blocks.len() > 20,
            "expected many cold blocks, got {}",
            idx.cold_blocks.len()
        );
        assert_eq!(idx.stats().hot_clips, HOT_CLIPS);
        assert_eq!(idx.len(), total as usize);

        // Verify 100% parity after hot + cold Zstd compaction.
        for (raw, expected) in &baseline {
            let q = ParsedQuery::parse(raw);
            let actual = idx.search(&q, None, 100, 0);
            assert_eq!(actual, *expected, "cold parity mismatch for {raw:?}");
        }

        // Verify incremental prefix narrowing and backspace widening stay exact.
        for raw in [
            "n",
            "ne",
            "nee",
            "need",
            "needle",
            "needle type:code",
            "needle is:saved",
            "need",
            "n",
            "",
        ] {
            let q = ParsedQuery::parse(raw);
            let cached = idx.search(&q, None, 100, 0);
            let fresh = idx.clone().search(&q, None, 100, 0);
            assert_eq!(cached, fresh, "cache narrowing mismatch for {raw:?}");
        }

        // Verify SearchOptions skipping facets & histogram preserves ids and scalar stats.
        let q = ParsedQuery::parse("needle");
        let full = idx.search_with_options(&q, None, 50, 0, SearchOptions::default());
        let lean = idx.search_with_options(
            &q,
            None,
            50,
            0,
            SearchOptions {
                include_facets: false,
                include_day_histogram: false,
            },
        );
        assert_eq!(lean.ids, full.ids);
        assert_eq!(lean.total_matches, full.total_matches);
        assert_eq!(lean.oldest_ms, full.oldest_ms);
        assert_eq!(lean.newest_ms, full.newest_ms);
        assert_eq!(lean.saved_count, full.saved_count);
        assert!(lean.top_apps.is_empty());
        assert!(lean.top_sites.is_empty());
        assert!(lean.top_langs.is_empty());
        assert!(lean.top_devices.is_empty());
        assert!(lean.day_histogram.is_empty());

        // Hit the exact-cache fast path with lean options too.
        let lean_cached = idx.search_with_options(
            &q,
            None,
            50,
            0,
            SearchOptions {
                include_facets: false,
                include_day_histogram: false,
            },
        );
        assert_eq!(lean_cached, lean);
        assert_eq!(lean_cached.recencies_ms.len(), lean_cached.ids.len());
        assert_eq!(lean_cached.recencies_ms, full.recencies_ms);

        // Upsert replacing a cold item with SourceContext keeps AgentPolicy isolated.
        let (cold_id, cold_ms) = *expected_rows.last().unwrap();
        let replacement = make_synthetic_item(
            total + 99,
            cold_ms,
            "replaced cold item body",
            None,
            None,
            true,
            false,
        );
        let mut repl_with_same_id = replacement;
        repl_with_same_id.id = cold_id;
        let ctx = SourceContext {
            window_title: Some("ultra-secret-ctx-marker".into()),
            ..Default::default()
        };
        idx.upsert(&repl_with_same_id, 1, Some(&ctx), false);
        assert_eq!(
            idx.search(&ParsedQuery::parse("ultra-secret-ctx-marker"), None, 10, 0)
                .ids,
            vec![cold_id]
        );
        assert!(
            idx.search(
                &ParsedQuery::parse("ultra-secret-ctx-marker"),
                Some(&AgentPolicy::default()),
                10,
                0
            )
            .ids
            .is_empty()
        );
        // Removing a cold item and compacting again keeps remaining cold rows valid.
        let another_cold_id = expected_rows[expected_rows.len() - 5].0;
        idx.remove(another_cold_id);
        assert_eq!(idx.len(), (total - 1) as usize);
        idx.set_saved(expected_rows[expected_rows.len() - 10].0, true);
        idx.clear_search_cache();
        assert_eq!(idx.stats().cached_bytes, 0);
        idx.compact();
        assert_eq!(idx.len(), (total - 1) as usize);
        assert_eq!(
            idx.search(&ParsedQuery::parse("replaced cold"), None, 10, 0)
                .ids,
            vec![cold_id]
        );
        assert!(
            idx.search(&ParsedQuery::parse("ultra-secret-ctx-marker"), None, 10, 0)
                .ids
                .contains(&cold_id)
        );
        assert!(
            idx.search(
                &ParsedQuery::parse("ultra-secret-ctx-marker"),
                Some(&AgentPolicy::default()),
                10,
                0
            )
            .ids
            .is_empty()
        );
    }

    #[test]
    fn mem_index_search_is_fast_on_25k_items() {
        let mut idx = MemIndex::new();
        let base_ms = 1_766_586_000_000u64;
        for i in 0..25_000u64 {
            let ms = base_ms + i * 1_000;
            let body = if i % 250 == 0 {
                format!("invoice reconciliation needle {i}")
            } else {
                format!("ordinary clipboard entry number {i}")
            };
            let item = make_synthetic_item(i, ms, &body, None, None, i % 100 == 0, false);
            let start = u32::try_from(idx.hot_arena.len()).unwrap();
            append_folded_parts(
                &mut idx.hot_arena,
                item.title.as_deref(),
                &item.search_text,
                None,
            );
            let end = u32::try_from(idx.hot_arena.len()).unwrap();
            let mask = compute_char_mask(&idx.hot_arena[start as usize..end as usize]);
            idx.recency.push(i64::MAX - i as i64);
            idx.updated_at_ms.push(ms);
            idx.ids.push(item.id);
            idx.kinds.push(encode_kind(item.kind));
            idx.langs.push(NONE_U8);
            idx.flags.push(if item.is_saved { FLAG_SAVED } else { 0 });
            idx.app_ids.push(NONE_U16);
            idx.site_ids.push(NONE_U16);
            idx.device_ids.push(0);
            idx.text_refs.push(RowTextRef {
                block_id: HOT_BLOCK,
                offset: start,
                len: end - start,
            });
            idx.char_mask.push(mask);
        }
        idx.devices.push("mac".into());
        idx.device_display.push("mac".into());
        idx.device_lookup.insert("mac".into(), 0);
        idx.min_day = day_of(base_ms);
        idx.max_day = day_of(base_ms + 25_000 * 1_000);
        idx.compact();

        #[expect(
            clippy::disallowed_methods,
            reason = "test benchmark measuring wall-clock search latency"
        )]
        let started = std::time::Instant::now();
        let res = idx.search(&ParsedQuery::parse("needle"), None, 60, 0);
        let elapsed = started.elapsed();
        assert_eq!(res.total_matches, 100);
        assert_eq!(res.ids.len(), 60);
        assert!(elapsed.as_millis() < 200, "search took {elapsed:?}");
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test benchmark measuring wall-clock search latency"
    )]
    fn mem_index_25k_memory_and_speed() {
        let mut idx = MemIndex::new();
        let base_ms = 1_766_586_000_000u64;
        let total = 25_000u64;
        let apps = [
            ("dev.zed.Zed", "Zed"),
            ("com.google.Chrome", "Chrome"),
            ("com.apple.Terminal", "Terminal"),
            ("com.tinyspeck.slackmacgap", "Slack"),
            ("md.obsidian", "Obsidian"),
        ];
        let sites = [
            Some("https://github.com/fairly-certain/shelf/pull/42"),
            Some("https://doc.rust-lang.org/std/collections/struct.HashMap.html"),
            Some("https://linear.app/fairly-certain/issue/SHF-123"),
            None,
            None,
        ];
        let prose = "The quick brown fox reviews the architecture notes for the desktop clipboard engine, checking WAL checkpoints, FTS5 tokenisation, Zstd frame sizing, and deterministic layout rendering across Retina displays. ";
        let code = "pub fn reconcile_batch(items: &[ClipItem], limit: usize) -> Result<Vec<ItemId>, StoreError> {\n    let mut out = Vec::with_capacity(limit.min(items.len()));\n    for item in items.iter().take(limit) {\n        if item.deleted_at_ms.is_none() {\n            out.push(item.id);\n        }\n    }\n    Ok(out)\n}\n";

        idx.reserve_columns(total as usize);
        for i in 0..total {
            let ms = base_ms + (total - i) * 30_000;
            let (bundle, name) = apps[(i as usize) % apps.len()];
            let site_url = sites[(i as usize) % sites.len()];
            let body = if i % 250 == 0 {
                format!("{prose}{prose}invoice reconciliation needle-{i} {code}")
            } else if i % 3 == 0 {
                format!("{code}\n// clip {i} summary:\n{prose}")
            } else {
                format!("Clip #{i}: {prose}{prose}{prose}")
            };
            let app_id = idx.intern_app(bundle, name);
            let site_id = site_url
                .and_then(site_of)
                .map_or(NONE_U16, |s| idx.intern_site(&s));
            let device_id = idx.intern_device(if i % 5 == 0 { "linux-desk" } else { "mac" }, None);
            let mut flags = FLAG_INDEX_APP_NAME;
            if i % 40 == 0 {
                flags |= FLAG_SAVED;
            }
            if site_id != NONE_U16 {
                flags |= FLAG_HAS_PAGE;
            }
            let start = u32::try_from(idx.hot_arena.len()).unwrap();
            append_folded_parts(&mut idx.hot_arena, None, &body, None);
            let end = u32::try_from(idx.hot_arena.len()).unwrap();
            let mask = compute_char_mask(&idx.hot_arena[start as usize..end as usize])
                | idx.app_char_masks[usize::from(app_id)];
            idx.recency.push(i64::MAX - i as i64);
            idx.updated_at_ms.push(ms);
            idx.ids.push(ItemId::from_unix_ms(
                ms,
                (i as u128).to_be_bytes()[6..16].try_into().unwrap(),
            ));
            idx.kinds.push(if i % 3 == 0 { 1 } else { 0 });
            idx.langs.push(if i % 3 == 0 { 0 } else { NONE_U8 });
            idx.flags.push(flags);
            idx.app_ids.push(app_id);
            idx.site_ids.push(site_id);
            idx.device_ids.push(device_id);
            idx.text_refs.push(RowTextRef {
                block_id: HOT_BLOCK,
                offset: start,
                len: end - start,
            });
            idx.char_mask.push(mask);
        }
        idx.compact();

        let stats = idx.stats();
        eprintln!(
            "mem_index 25k stats: raw_text={}B hot={}B cold_comp={}B cold_raw={}B cols={}B filter={}B intern={}B total={}B ratio={:.2}x",
            stats.raw_uncompressed_text_bytes,
            stats.hot_arena_bytes,
            stats.cold_compressed_bytes,
            stats.cold_uncompressed_bytes,
            stats.column_bytes,
            stats.filter_bytes,
            stats.intern_bytes,
            stats.total_bytes,
            stats.raw_uncompressed_text_bytes as f64 / stats.total_bytes.max(1) as f64,
        );
        assert!(
            stats.total_bytes < stats.raw_uncompressed_text_bytes,
            "expected total heap ({}) < raw uncompressed text ({})",
            stats.total_bytes,
            stats.raw_uncompressed_text_bytes
        );

        let bench = |label: &str, raw: &str, lean: bool| -> MemSearchResult {
            let q = ParsedQuery::parse(raw);
            let opts = if lean {
                SearchOptions {
                    include_facets: false,
                    include_day_histogram: false,
                }
            } else {
                SearchOptions::default()
            };
            let t0 = std::time::Instant::now();
            let res = idx.search_with_options(&q, None, 60, 0, opts);
            let dt = t0.elapsed();
            eprintln!(
                "mem_index 25k [{label}] {raw:?} -> {} hits in {dt:?}",
                res.total_matches
            );
            res
        };

        let empty_res = bench("empty-cold", "", false);
        assert_eq!(empty_res.total_matches, total as usize);
        let needle_res = bench("needle-cold", "needle", false);
        assert_eq!(needle_res.total_matches, 100);
        let one_char_res = bench("1-char", "z", false);
        assert!(one_char_res.total_matches > 0);
        let filter_res = bench("filter", "type:code is:saved site:github.com", false);
        assert!(filter_res.total_matches > 0);
        let inc1 = bench("inc-1", "invo", true);
        let inc2 = bench("inc-2", "invoi", true);
        let inc3 = bench("inc-3", "invoice", true);
        assert_eq!(inc1.total_matches, 100);
        assert_eq!(inc2.total_matches, 100);
        assert_eq!(inc3.total_matches, 100);
        let _ = bench("empty-cached-lean", "", true);

        // Realistic high-entropy 25k-clip corpus (~700 B/clip) with a 4,000-word vocabulary,
        // varied URLs, and code identifiers generated via deterministic xorshift64.
        let vocab: Vec<String> = {
            let prefixes = [
                "al", "an", "ar", "ba", "be", "br", "ca", "ch", "co", "cr", "da", "de", "di", "dr",
                "el", "en", "er", "ex", "fa", "fi", "fl", "fo", "fr", "ga", "ge", "gr", "ha", "he",
                "hi", "ho", "in", "ja", "ke", "la", "le", "li", "lo", "ma", "me", "mi", "mo", "na",
                "ne", "no", "op", "or", "pa", "pe", "pl", "po", "pr", "qu", "ra", "re", "ri", "ro",
                "sa", "se", "sh", "si", "so", "st", "su", "te",
            ];
            let suffixes = [
                "able", "ack", "act", "ade", "age", "ain", "air", "ale", "alk", "all", "and",
                "ang", "ant", "are", "ark", "arm", "art", "ase", "ash", "ask", "ate", "ave", "awn",
                "ect", "edge", "eed", "eep", "eer", "ell", "elt", "end", "ent", "ere", "ern",
                "ers", "ert", "ess", "est", "eth", "ice", "ick", "ide", "ied", "ier", "ift", "igh",
                "ike", "ild", "ile", "ill", "ime", "ind", "ine", "ing", "ink", "int", "ion", "ipe",
                "ire", "irk", "ish", "ist", "ite", "ive",
            ];
            let mut words = Vec::with_capacity(prefixes.len() * suffixes.len());
            for p in prefixes {
                for s in suffixes {
                    words.push(format!("{p}{s}"));
                }
            }
            words
        };
        assert!(vocab.len() >= 4_000);
        let common = [
            "the", "and", "for", "with", "that", "from", "this", "into", "when", "then", "will",
            "have", "code", "data", "item", "path", "node", "rust", "sync", "read", "write",
            "check", "build", "query", "index", "cache", "block", "frame", "store", "state",
        ];

        let mut rng = 0x9E37_79B9_7F4A_7C15u64;
        let mut next_u64 = || -> u64 {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };

        let mut real_idx = MemIndex::new();
        real_idx.reserve_columns(total as usize);
        let mut body_buf = String::with_capacity(1024);
        for i in 0..total {
            let ms = base_ms + (total - i) * 30_000;
            let (bundle, name) = apps[(next_u64() as usize) % apps.len()];
            let site_url = if next_u64() % 3 == 0 {
                Some("https://github.com/fairly-certain/shelf/issues")
            } else {
                sites[(next_u64() as usize) % sites.len()]
            };
            body_buf.clear();
            let word_count = 65 + (next_u64() as usize % 55); // ~700 bytes/clip average
            for w in 0..word_count {
                if w > 0 {
                    body_buf.push(' ');
                }
                let r = next_u64();
                if r % 10 < 3 {
                    body_buf.push_str(common[(r as usize / 10) % common.len()]);
                } else if r % 17 == 0 {
                    let id_a = &vocab[(r as usize >> 8) % vocab.len()];
                    let id_b = &vocab[(r as usize >> 20) % vocab.len()];
                    body_buf.push_str(id_a);
                    body_buf.push('_');
                    body_buf.push_str(id_b);
                } else {
                    body_buf.push_str(&vocab[(r as usize) % vocab.len()]);
                }
            }
            if i % 250 == 0 {
                body_buf.push_str(" invoice reconciliation needle-");
                body_buf.push_str(&i.to_string());
            } else if i % 5 == 0 {
                body_buf.push_str(" https://");
                body_buf.push_str(&vocab[(next_u64() as usize) % vocab.len()]);
                body_buf.push_str(".example.dev/");
                body_buf.push_str(&vocab[(next_u64() as usize) % vocab.len()]);
                body_buf.push('/');
                body_buf.push_str(&(i * 37 % 99_991).to_string());
            }

            let app_id = real_idx.intern_app(bundle, name);
            let site_id = site_url
                .and_then(site_of)
                .map_or(NONE_U16, |s| real_idx.intern_site(&s));
            let device_id =
                real_idx.intern_device(if i % 5 == 0 { "linux-desk" } else { "mac" }, None);
            let mut flags = FLAG_INDEX_APP_NAME;
            if i % 40 == 0 {
                flags |= FLAG_SAVED;
            }
            if site_id != NONE_U16 {
                flags |= FLAG_HAS_PAGE;
            }
            let start = u32::try_from(real_idx.hot_arena.len()).unwrap();
            append_folded_parts(&mut real_idx.hot_arena, None, &body_buf, None);
            let end = u32::try_from(real_idx.hot_arena.len()).unwrap();
            let mask = compute_char_mask(&real_idx.hot_arena[start as usize..end as usize])
                | real_idx.app_char_masks[usize::from(app_id)];
            real_idx.recency.push(i64::MAX - i as i64);
            real_idx.updated_at_ms.push(ms);
            real_idx.ids.push(ItemId::from_unix_ms(
                ms,
                (i as u128).to_be_bytes()[6..16].try_into().unwrap(),
            ));
            real_idx.kinds.push(if i % 3 == 0 { 1 } else { 0 });
            real_idx.langs.push(if i % 3 == 0 { 0 } else { NONE_U8 });
            real_idx.flags.push(flags);
            real_idx.app_ids.push(app_id);
            real_idx.site_ids.push(site_id);
            real_idx.device_ids.push(device_id);
            real_idx.text_refs.push(RowTextRef {
                block_id: HOT_BLOCK,
                offset: start,
                len: end - start,
            });
            real_idx.char_mask.push(mask);
        }
        real_idx.compact();

        let rs = real_idx.stats();
        eprintln!(
            "mem_index realistic-25k stats: raw_text={}B hot={}B cold_comp={}B cold_raw={}B cols={}B filter={}B intern={}B total={}B ratio={:.2}x",
            rs.raw_uncompressed_text_bytes,
            rs.hot_arena_bytes,
            rs.cold_compressed_bytes,
            rs.cold_uncompressed_bytes,
            rs.column_bytes,
            rs.filter_bytes,
            rs.intern_bytes,
            rs.total_bytes,
            rs.raw_uncompressed_text_bytes as f64 / rs.total_bytes.max(1) as f64,
        );
        assert!(
            rs.total_bytes < rs.raw_uncompressed_text_bytes,
            "expected realistic total heap ({}) < raw uncompressed text ({})",
            rs.total_bytes,
            rs.raw_uncompressed_text_bytes
        );

        let rbench = |label: &str, raw: &str, lean: bool| -> MemSearchResult {
            let q = ParsedQuery::parse(raw);
            let opts = if lean {
                SearchOptions {
                    include_facets: false,
                    include_day_histogram: false,
                }
            } else {
                SearchOptions::default()
            };
            let t0 = std::time::Instant::now();
            let res = real_idx.search_with_options(&q, None, 60, 0, opts);
            let dt = t0.elapsed();
            eprintln!(
                "mem_index realistic-25k [{label}] {raw:?} -> {} hits in {dt:?}",
                res.total_matches
            );
            res
        };

        let r_empty = rbench("empty-cold", "", false);
        assert_eq!(r_empty.total_matches, total as usize);
        let r_needle = rbench("needle-cold", "needle", false);
        assert_eq!(r_needle.total_matches, 100);
        let r_one_char = rbench("1-char", "z", false);
        assert!(r_one_char.total_matches > 0);
        let r_filter = rbench("filter", "type:code is:saved site:github.com", false);
        assert!(r_filter.total_matches > 0);
        let r_inc1 = rbench("inc-1", "invo", true);
        let r_inc2 = rbench("inc-2", "invoi", true);
        let r_inc3 = rbench("inc-3", "invoice", true);
        assert!(r_inc1.total_matches >= 100);
        assert!(r_inc2.total_matches >= 100);
        assert!(r_inc3.total_matches >= 100);
        let _ = rbench("empty-cached-lean", "", true);
    }

    #[test]
    fn cached_paginated_search_preserves_recencies_for_non_uuidv7_ids() {
        let mut idx = MemIndex::default();
        let base_ms = 1_766_586_000_000u64;
        let mut expected_by_id = HashMap::new();
        for i in 0..10u64 {
            let ts = base_ms - i * 60_000;
            // Construct non-UUIDv7 (UUIDv4) IDs whose first 48 bits look like huge bogus timestamps.
            let mut raw = [0u8; 16];
            let bogus_ts = (0x6239_4500_0000u64 + i * 0x10_000).to_be_bytes();
            raw[0..6].copy_from_slice(&bogus_ts[2..8]);
            raw[6] = 0x40 | (i as u8 & 0x0f);
            raw[7] = i as u8;
            raw[8] = 0x80;
            raw[15] = i as u8;
            let id = ItemId(raw);
            assert_eq!(id.checked_timestamp_ms(), None);

            let mut item = make_synthetic_item(
                i,
                ts,
                &format!("paginated item {i}"),
                None,
                None,
                false,
                false,
            );
            item.id = id;
            expected_by_id.insert(id, ts);
            idx.upsert(&item, 1, None, false);
        }
        let q = ParsedQuery::default();
        // Prime exact cache with page 1 (full options).
        let page1 = idx.search_with_options(&q, None, 4, 0, SearchOptions::default());
        assert_eq!(page1.ids.len(), 4);
        assert_eq!(page1.recencies_ms.len(), 4);

        // Hit CacheHit::Exact fast path for page 2 (offset > 0, no facets, no histogram).
        let page2 = idx.search_with_options(
            &q,
            None,
            4,
            4,
            SearchOptions {
                include_facets: false,
                include_day_histogram: false,
            },
        );
        assert_eq!(page2.ids.len(), 4);
        assert_eq!(page2.recencies_ms.len(), page2.ids.len());
        for (&id, &recency) in page2.ids.iter().zip(page2.recencies_ms.iter()) {
            assert_eq!(recency, expected_by_id[&id]);
            assert_ne!(recency, id.timestamp_ms());
        }
    }
}
