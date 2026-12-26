//! Local-only quantised `int8` semantic embedding cache (`item_vectors`), brute-force cosine
//! [`VectorIndex`], and search-miss audition helpers.
//!
//! Vectors stay strictly local (never synced over peer sync, never read or written during live
//! clipboard capture). `item_vectors` is a standard rowid table (`INTEGER PRIMARY KEY`) so erased
//! clip embeddings are zeroed cleanly under `PRAGMA secure_delete = ON`.

use std::collections::HashSet;
use std::io;
use std::str::FromStr;

use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use shelf_core::{ParsedQuery, hash_bytes};
use shelf_protocol::{ClipItem, ItemDetails, ItemId};

use crate::StoreError;
use crate::address::site_of;
use crate::db::{ShelfStore, lossy_text, to_i64};
use crate::events::{EVENT_KIND_SEARCH_MISS, record_event_in_tx};

/// Default embedding dimension matching full `EmbeddingGemma 2` output.
pub const DEFAULT_VECTOR_DIM: u16 = 768;
/// Minimum supported embedding dimension for configuration validation.
pub const MIN_VECTOR_DIM: u16 = 64;
/// Maximum supported embedding dimension for configuration validation.
pub const MAX_VECTOR_DIM: u16 = 4096;
/// Maximum UTF-8 byte length fed into the embedding model per clip.
pub const MAX_EMBED_INPUT_BYTES: usize = 8 * 1024;
/// Default minimum cosine similarity threshold for meaning search hits.
pub const DEFAULT_MEANING_MIN_SCORE: f32 = 0.25;
/// Maximum UTF-8 character length recorded for a local `search_miss` query string.
const MAX_SEARCH_MISS_QUERY_CHARS: usize = 256;
/// Settings key storing a monotonic generation counter for `item_vectors` mutations.
const SETTING_VECTOR_REVISION_GEN: &str = "vector_revision_gen";

fn read_vector_generation(conn: &rusqlite::Connection) -> Result<u64, StoreError> {
    let raw: Option<String> = conn
        .prepare_cached("SELECT value_json FROM settings WHERE key = ?1")?
        .query_row(params![SETTING_VECTOR_REVISION_GEN], |r| r.get(0))
        .optional()?;
    Ok(raw
        .and_then(|s| serde_json::from_str::<u64>(&s).ok())
        .unwrap_or(0))
}

fn bump_vector_generation_in_tx(tx: &rusqlite::Transaction<'_>) -> Result<u64, StoreError> {
    let next = read_vector_generation(tx)?.saturating_add(1);
    tx.prepare_cached(
        "INSERT INTO settings (key, value_json) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json",
    )?
    .execute(params![SETTING_VECTOR_REVISION_GEN, next.to_string()])?;
    Ok(next)
}

fn mix_vector_stamp(max_ts: u64, generation: u64) -> u64 {
    if max_ts == 0 && generation == 0 {
        return 0;
    }
    let mut buf = [0u8; 16];
    buf[..8].copy_from_slice(&max_ts.to_le_bytes());
    buf[8..].copy_from_slice(&generation.to_le_bytes());
    let digest = blake3::hash(&buf);
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&digest.as_bytes()[..8]);
    u64::from_le_bytes(bytes).max(1)
}

/// Active clip awaiting embedding with its bounded text input and content hash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VectorPendingClip {
    pub item_id: ItemId,
    pub recency: i64,
    pub text_hash: String,
    pub embed_input: String,
}

/// Summary counts of embedding coverage across active eligible clips.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VectorStats {
    pub total_eligible: u64,
    pub indexed_current_model: u64,
    pub indexed_other_model: u64,
    pub pending: u64,
    pub dim: u16,
    pub bytes_stored: u64,
}

/// Single ranked result returned by [`VectorIndex::search`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VectorHit {
    pub item_id: ItemId,
    pub score: f32,
}

/// Local search-miss pair recorded when a user finds a clip after an unsuccessful search.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchMissPair {
    pub seq: i64,
    pub at_ms: u64,
    pub query: String,
    pub item_id: ItemId,
}

fn invalid_input(msg: impl Into<String>) -> StoreError {
    StoreError::Io(io::Error::new(io::ErrorKind::InvalidInput, msg.into()))
}

/// Builds bounded, trimmed embedding input from a clip's optional `title` and `search_text`,
/// truncated cleanly on a UTF-8 char boundary to at most [`MAX_EMBED_INPUT_BYTES`].
#[must_use]
pub fn embed_input_for_item(title: Option<&str>, search_text: &str) -> String {
    let body = search_text.trim();
    let combined = match title.map(str::trim).filter(|t| !t.is_empty()) {
        Some(t) if body.is_empty() => t.to_owned(),
        Some(t) => format!("{t}\n{body}"),
        None => body.to_owned(),
    };
    if combined.len() <= MAX_EMBED_INPUT_BYTES {
        return combined;
    }
    let cut = combined.floor_char_boundary(MAX_EMBED_INPUT_BYTES);
    combined[..cut].trim_end().to_owned()
}

/// Pure predicate matching all active non-text filters of `query` against a [`ClipItem`].
///
/// Matches SQLite `search.rs` semantics for `kind`, `lang`, `app`, `site`, `device`, `saved_only`,
/// `agent_only`, `human_only`, `has_page`, `away_only`, `sources`, `after_ms`, `before_ms`, and
/// `recent_or_saved_after_ms`.
///
/// Because [`ClipItem`] does not carry SQLite-only `actor_kind`, `received`, or `sync_peers`
/// display names, `agent_only`/`human_only`/`sources.agent` inspect `source_app.bundle_id` for the
/// `agent.` prefix, `device` matches `origin_device`, `away_only` checks non-empty representations,
/// and `sources.other_device` cannot match from a `ClipItem` alone.
#[must_use]
pub fn item_matches_query(item: &ClipItem, query: &ParsedQuery) -> bool {
    if let Some(kind) = query.kind
        && item.kind != kind
    {
        return false;
    }
    if let Some(lang) = query.lang {
        let item_lang = match &item.details {
            ItemDetails::Code(meta) => Some(meta.language),
            _ => None,
        };
        if item_lang != Some(lang) {
            return false;
        }
    }
    if let Some(after_ms) = query.after_ms
        && item.updated_at_ms < after_ms
    {
        return false;
    }
    if let Some(before_ms) = query.before_ms
        && item.updated_at_ms >= before_ms
    {
        return false;
    }
    if let Some(cutoff_ms) = query.recent_or_saved_after_ms
        && item.updated_at_ms < cutoff_ms
        && !item.is_saved
    {
        return false;
    }
    if query.saved_only && !item.is_saved {
        return false;
    }
    let is_agent = item.source_app.as_ref().is_some_and(|a| {
        a.bundle_id
            .get(..6)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("agent."))
    });
    if query.human_only && is_agent {
        return false;
    }
    if query.agent_only && !is_agent {
        return false;
    }
    if query.away_only && item.representations.is_empty() {
        return false;
    }
    let need_site = query.has_page || query.site.is_some() || query.sources.web;
    let item_site = if need_site {
        item.source_url.as_deref().and_then(site_of)
    } else {
        None
    };
    if query.has_page && item_site.is_none() {
        return false;
    }
    if let Some(site) = &query.site {
        let needle = format!(".{site}");
        if !item_site
            .as_deref()
            .is_some_and(|s| format!(".{s}").contains(&needle))
        {
            return false;
        }
    }
    if query.sources.any() {
        let matched_source =
            (query.sources.web && item_site.is_some()) || (query.sources.agent && is_agent);
        if !matched_source {
            return false;
        }
    }
    if let Some(app) = &query.app {
        let needle = app.to_lowercase();
        let matched = item.source_app.as_ref().is_some_and(|a| {
            let haystack = format!("{}\n{}", a.name.to_lowercase(), a.bundle_id.to_lowercase());
            haystack.contains(&needle)
        });
        if !matched {
            return false;
        }
    }
    if let Some(device) = &query.device {
        let needle = device.to_lowercase();
        if !item.origin_device.as_str().to_lowercase().contains(&needle) {
            return false;
        }
    }
    true
}

/// Returns the BLAKE3 hex digest of `text` used as `item_vectors.content_hash`.
///
/// When OCR text is later appended to `items.search_text`, this hash changes and the next
/// `shelf-sense embed` pass automatically re-embeds the clip once.
#[must_use]
pub fn embed_text_hash(text: &str) -> String {
    hash_bytes(text.as_bytes()).to_hex()
}

/// Slices `vec` to `target_dim` (supporting MRL truncation such as 768 -> 256), rejects empty,
/// short, non-finite, or zero-norm vectors, L2-normalises, and symmetrically quantises to `i8`
/// (`-127..=127`) stored as raw bytes (`u8`).
pub fn quantise_int8(vec: &[f32], target_dim: usize) -> Result<(f32, Vec<u8>), StoreError> {
    if target_dim == 0 || vec.len() < target_dim {
        return Err(invalid_input(format!(
            "cannot quantise vector of len {} to target_dim {target_dim}",
            vec.len()
        )));
    }
    let slice = &vec[..target_dim];
    let mut norm_sq = 0.0f64;
    for &x in slice {
        if !x.is_finite() {
            return Err(invalid_input("embedding vector contains NaN or Inf"));
        }
        let xf = f64::from(x);
        norm_sq += xf * xf;
    }
    if norm_sq == 0.0 || !norm_sq.is_finite() {
        return Err(invalid_input("embedding vector has zero or invalid norm"));
    }
    let inv_norm = 1.0 / norm_sq.sqrt();
    let mut max_abs = 0.0f64;
    let mut normed = Vec::with_capacity(target_dim);
    for &x in slice {
        let v = f64::from(x) * inv_norm;
        let av = v.abs();
        if av > max_abs {
            max_abs = av;
        }
        normed.push(v);
    }
    let scale = (max_abs / 127.0) as f32;
    if !scale.is_finite() || scale <= 0.0 {
        return Err(invalid_input("quantisation scale underflowed"));
    }
    let inv_scale = 1.0 / f64::from(scale);
    let mut out = Vec::with_capacity(target_dim);
    for v in normed {
        let q = (v * inv_scale).round().clamp(-127.0, 127.0) as i8;
        out.push(q as u8);
    }
    Ok((scale, out))
}

#[inline]
fn dot_i8(a: &[i8], b: &[i8]) -> i32 {
    let mut acc = 0i32;
    let (a_chunks, a_rem) = a.as_chunks::<8>();
    let (b_chunks, b_rem) = b.as_chunks::<8>();
    for (ac, bc) in a_chunks.iter().zip(b_chunks.iter()) {
        let mut lane = 0i32;
        for i in 0..8 {
            lane += i32::from(ac[i]) * i32::from(bc[i]);
        }
        acc += lane;
    }
    for (&av, &bv) in a_rem.iter().zip(b_rem.iter()) {
        acc += i32::from(av) * i32::from(bv);
    }
    acc
}

/// Flat row-major in-memory `int8` vector index for fast pure-safe brute-force cosine scans.
#[derive(Debug, Clone)]
pub struct VectorIndex {
    model_name: String,
    model_version: String,
    dim: usize,
    ids: Vec<ItemId>,
    scales: Vec<f32>,
    vecs: Vec<i8>,
}

impl VectorIndex {
    /// Loads the active non-deleted vectors from `store` into contiguous slices.
    ///
    /// When `model_name` and `model_version` are `None`, selects the most-populated
    /// `(model_name, model_version, dim)` group in `item_vectors` (returning `Ok(None)` when empty).
    pub fn load_active(
        store: &ShelfStore,
        model_name: Option<&str>,
        model_version: Option<&str>,
    ) -> Result<Option<Self>, StoreError> {
        let picked: Option<(String, String, i64)> = match (model_name, model_version) {
            (Some(mn), Some(mv)) => store
                .conn
                .prepare_cached(
                    "SELECT v.model_name, v.model_version, v.dim
                     FROM item_vectors v
                     INNER JOIN items i ON i.seq = v.item_seq
                     WHERE i.deleted_at_ms IS NULL
                       AND v.model_name = ?1
                       AND v.model_version = ?2
                     GROUP BY v.model_name, v.model_version, v.dim
                     ORDER BY count(*) DESC, v.dim DESC
                     LIMIT 1",
                )?
                .query_row(params![mn, mv], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .optional()?,
            (Some(mn), None) => store
                .conn
                .prepare_cached(
                    "SELECT v.model_name, v.model_version, v.dim
                     FROM item_vectors v
                     INNER JOIN items i ON i.seq = v.item_seq
                     WHERE i.deleted_at_ms IS NULL
                       AND v.model_name = ?1
                     GROUP BY v.model_name, v.model_version, v.dim
                     ORDER BY count(*) DESC, v.model_version ASC, v.dim DESC
                     LIMIT 1",
                )?
                .query_row(params![mn], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .optional()?,
            (None, Some(mv)) => store
                .conn
                .prepare_cached(
                    "SELECT v.model_name, v.model_version, v.dim
                     FROM item_vectors v
                     INNER JOIN items i ON i.seq = v.item_seq
                     WHERE i.deleted_at_ms IS NULL
                       AND v.model_version = ?1
                     GROUP BY v.model_name, v.model_version, v.dim
                     ORDER BY count(*) DESC, v.model_name ASC, v.dim DESC
                     LIMIT 1",
                )?
                .query_row(params![mv], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .optional()?,
            (None, None) => store
                .conn
                .prepare_cached(
                    "SELECT v.model_name, v.model_version, v.dim
                     FROM item_vectors v
                     INNER JOIN items i ON i.seq = v.item_seq
                     WHERE i.deleted_at_ms IS NULL
                     GROUP BY v.model_name, v.model_version, v.dim
                     ORDER BY count(*) DESC, v.model_name ASC, v.model_version ASC, v.dim DESC
                     LIMIT 1",
                )?
                .query_row([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .optional()?,
        };
        let Some((mn, mv, dim_i64)) = picked else {
            return Ok(None);
        };
        let Ok(dim_u16) = u16::try_from(dim_i64) else {
            return Ok(None);
        };
        if !(MIN_VECTOR_DIM..=MAX_VECTOR_DIM).contains(&dim_u16) {
            return Ok(None);
        }
        let dim = usize::from(dim_u16);

        let mut stmt = store.conn.prepare_cached(
            "SELECT v.item_id, v.scale, v.vec
             FROM item_vectors v
             INNER JOIN items i ON i.seq = v.item_seq
             WHERE i.deleted_at_ms IS NULL
               AND v.model_name = ?1
               AND v.model_version = ?2
               AND v.dim = ?3
             ORDER BY i.recency DESC",
        )?;
        let mut rows = stmt.query(params![mn, mv, dim_i64])?;
        let mut ids = Vec::new();
        let mut scales = Vec::new();
        let mut vecs = Vec::new();
        while let Some(row) = rows.next()? {
            let id_str = lossy_text(row, 0)?;
            let Ok(item_id) = id_str.parse::<ItemId>() else {
                continue;
            };
            let scale_f64: f64 = row.get(1)?;
            let scale = scale_f64 as f32;
            if !scale.is_finite() || scale <= 0.0 {
                continue;
            }
            let blob: Vec<u8> = row.get(2)?;
            if blob.len() != dim {
                continue;
            }
            ids.push(item_id);
            scales.push(scale);
            vecs.extend(blob.into_iter().map(|b| b as i8));
        }
        if ids.is_empty() {
            return Ok(None);
        }
        Ok(Some(Self {
            model_name: mn,
            model_version: mv,
            dim,
            ids,
            scales,
            vecs,
        }))
    }

    /// Scans all indexed vectors against `query_vec` (L2-normalised and quantised to `i8`),
    /// returning up to `top_k` hits with `score >= min_score` sorted descending by score.
    #[must_use]
    pub fn search(
        &self,
        query_vec: &[f32],
        top_k: usize,
        min_score: f32,
        exclude: &HashSet<ItemId>,
    ) -> Vec<VectorHit> {
        if top_k == 0 || self.ids.is_empty() || query_vec.len() < self.dim {
            return Vec::new();
        }
        let Ok((q_scale, q_bytes)) = quantise_int8(query_vec, self.dim) else {
            return Vec::new();
        };
        let q_i8: Vec<i8> = q_bytes.into_iter().map(|b| b as i8).collect();
        let mut hits = Vec::new();
        for (idx, (&item_id, &doc_scale)) in self.ids.iter().zip(self.scales.iter()).enumerate() {
            if exclude.contains(&item_id) {
                continue;
            }
            let start = idx * self.dim;
            let doc_slice = &self.vecs[start..start + self.dim];
            let dot = dot_i8(doc_slice, &q_i8);
            let score = (dot as f32) * doc_scale * q_scale;
            if score.is_finite() && score >= min_score {
                hits.push(VectorHit { item_id, score });
            }
        }
        hits.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.item_id.cmp(&b.item_id))
        });
        hits.truncate(top_k);
        hits
    }

    /// Removes any rows whose ID appears in `ids` in-place while preserving alignment between
    /// `ids`, `scales`, and flat `vecs`. Returns the number of removed rows.
    pub fn remove_ids(&mut self, ids: &[ItemId]) -> usize {
        if ids.is_empty() || self.ids.is_empty() {
            return 0;
        }
        let drop_set: HashSet<ItemId> = ids.iter().copied().collect();
        let dim = self.dim;
        let old_len = self.ids.len();
        let mut write = 0usize;
        for read in 0..old_len {
            let item_id = self.ids[read];
            if drop_set.contains(&item_id) {
                continue;
            }
            if write != read {
                self.ids[write] = item_id;
                self.scales[write] = self.scales[read];
                let src = read * dim;
                let dst = write * dim;
                self.vecs.copy_within(src..src + dim, dst);
            }
            write += 1;
        }
        let removed = old_len - write;
        if removed > 0 {
            self.ids.truncate(write);
            self.scales.truncate(write);
            self.vecs.truncate(write * dim);
        }
        removed
    }

    /// Model name of the vectors stored in this index.
    #[must_use]
    pub fn model_name(&self) -> &str {
        &self.model_name
    }

    /// Model version of the vectors stored in this index.
    #[must_use]
    pub fn model_version(&self) -> &str {
        &self.model_version
    }

    /// Embedding dimension of each row in this index.
    #[must_use]
    pub const fn dim(&self) -> usize {
        self.dim
    }

    /// Number of indexed active clips.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.ids.len()
    }

    /// Returns `true` when the index contains no vectors.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    /// Approximate heap bytes occupied by the flat buffers.
    #[must_use]
    pub const fn heap_bytes(&self) -> usize {
        self.ids.len() * std::mem::size_of::<ItemId>()
            + self.scales.len() * std::mem::size_of::<f32>()
            + self.vecs.len() * std::mem::size_of::<i8>()
    }
}

impl ShelfStore {
    /// Returns `(active_count, revision_stamp)` for `item_vectors` joined with active non-deleted
    /// `items` so callers can detect hide/restore, deletion, clear, and in-place vector
    /// replacements cheaply without reloading the full index.
    pub fn vector_revision(&self) -> Result<(u64, u64), StoreError> {
        let (count, max_ts): (i64, i64) = self
            .conn
            .prepare_cached(
                "SELECT count(*), coalesce(max(v.indexed_at_ms), 0)
                 FROM item_vectors v
                 INNER JOIN items i ON i.seq = v.item_seq
                 WHERE i.deleted_at_ms IS NULL",
            )?
            .query_row([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let generation = read_vector_generation(&self.conn)?;
        let active_count = u64::try_from(count.max(0)).unwrap_or(0);
        let max_indexed_at_ms = u64::try_from(max_ts.max(0)).unwrap_or(0);
        Ok((
            active_count,
            mix_vector_stamp(max_indexed_at_ms, generation),
        ))
    }

    /// Returns the monotonic mutation generation counter maintained for `item_vectors`.
    pub fn vector_generation(&self) -> Result<u64, StoreError> {
        read_vector_generation(&self.conn)
    }

    /// Lists up to `limit` active eligible clips (newest `recency` first, strictly older than
    /// `before_recency` when provided) that do not yet have an `item_vectors` row matching
    /// `(model_name, model_version, dim, text_hash)`.
    pub fn list_unindexed_vectors(
        &self,
        model_name: &str,
        model_version: &str,
        dim: u16,
        before_recency: Option<i64>,
        limit: usize,
    ) -> Result<Vec<VectorPendingClip>, StoreError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let dim_i64 = i64::from(dim);
        let mut stmt = self.conn.prepare_cached(
            "SELECT i.id, i.recency, i.title, i.search_text,
                    v.content_hash, v.model_name, v.model_version, v.dim
             FROM items i
             LEFT JOIN item_vectors v ON v.item_seq = i.seq
             WHERE i.deleted_at_ms IS NULL
               AND (length(trim(i.search_text)) > 0 OR length(trim(coalesce(i.title, ''))) > 0)
               AND (?1 IS NULL OR i.recency < ?1)
             ORDER BY i.recency DESC",
        )?;
        let mut rows = stmt.query(params![before_recency])?;
        let mut pending = Vec::new();
        while let Some(row) = rows.next()? {
            if pending.len() >= limit {
                break;
            }
            let id_str = lossy_text(row, 0)?;
            let Ok(item_id) = id_str.parse::<ItemId>() else {
                continue;
            };
            let recency: i64 = row.get(1)?;
            let title: Option<String> = row.get(2)?;
            let search_text = lossy_text(row, 3)?;
            let embed_input = embed_input_for_item(title.as_deref(), &search_text);
            if embed_input.is_empty() {
                continue;
            }
            let text_hash = embed_text_hash(&embed_input);
            let v_hash: Option<String> = row.get(4)?;
            let v_model: Option<String> = row.get(5)?;
            let v_version: Option<String> = row.get(6)?;
            let v_dim: Option<i64> = row.get(7)?;
            if v_model.as_deref() == Some(model_name)
                && v_version.as_deref() == Some(model_version)
                && v_dim == Some(dim_i64)
                && v_hash.as_deref() == Some(text_hash.as_str())
            {
                continue;
            }
            pending.push(VectorPendingClip {
                item_id,
                recency,
                text_hash,
                embed_input,
            });
        }
        Ok(pending)
    }

    /// Upserts a quantised `int8` embedding vector inside an `IMMEDIATE` transaction.
    ///
    /// Returns `Ok(false)` if the item is missing, erased, or its current `embed_text_hash` no
    /// longer matches `text_hash` (stale guard if the item changed or gained OCR text mid-pass).
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors item_vectors columns explicitly without introducing a wrapper struct"
    )]
    pub fn set_item_vector(
        &mut self,
        item_id: ItemId,
        text_hash: &str,
        model_name: &str,
        model_version: &str,
        dim: u16,
        scale: f32,
        vec_bytes: &[u8],
        indexed_at_ms: u64,
    ) -> Result<bool, StoreError> {
        if !(MIN_VECTOR_DIM..=MAX_VECTOR_DIM).contains(&dim) {
            return Err(invalid_input(format!(
                "vector dim must be between {MIN_VECTOR_DIM} and {MAX_VECTOR_DIM}, got {dim}"
            )));
        }
        if vec_bytes.len() != usize::from(dim) {
            return Err(invalid_input(format!(
                "vector byte length {} does not match dim {dim}",
                vec_bytes.len()
            )));
        }
        if !scale.is_finite() || scale <= 0.0 {
            return Err(invalid_input("vector scale must be finite and positive"));
        }
        let id_str = item_id.to_string();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let row: Option<(i64, Option<String>, String)> = tx
            .prepare_cached(
                "SELECT seq, title, search_text
                 FROM items
                 WHERE id = ?1 AND deleted_at_ms IS NULL",
            )?
            .query_row(params![id_str], |r| {
                Ok((r.get(0)?, r.get(1)?, lossy_text(r, 2)?))
            })
            .optional()?;
        let Some((seq, title, search_text)) = row else {
            return Ok(false);
        };
        let current_input = embed_input_for_item(title.as_deref(), &search_text);
        if embed_text_hash(&current_input) != text_hash {
            return Ok(false);
        }
        tx.prepare_cached(
            "INSERT INTO item_vectors (
                 item_seq, item_id, content_hash, model_name, model_version,
                 dim, scale, vec, indexed_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(item_seq) DO UPDATE SET
                 item_id = excluded.item_id,
                 content_hash = excluded.content_hash,
                 model_name = excluded.model_name,
                 model_version = excluded.model_version,
                 dim = excluded.dim,
                 scale = excluded.scale,
                 vec = excluded.vec,
                 indexed_at_ms = excluded.indexed_at_ms",
        )?
        .execute(params![
            seq,
            id_str,
            text_hash,
            model_name,
            model_version,
            i64::from(dim),
            f64::from(scale),
            vec_bytes,
            to_i64(indexed_at_ms),
        ])?;
        bump_vector_generation_in_tx(&tx)?;
        tx.commit()?;
        Ok(true)
    }

    /// Computes embedding coverage statistics across all active eligible clips.
    pub fn vector_stats(
        &self,
        model_name: &str,
        model_version: &str,
        dim: u16,
    ) -> Result<VectorStats, StoreError> {
        let dim_i64 = i64::from(dim);
        let mut stmt = self.conn.prepare_cached(
            "SELECT i.title, i.search_text,
                    v.content_hash, v.model_name, v.model_version, v.dim, length(v.vec)
             FROM items i
             LEFT JOIN item_vectors v ON v.item_seq = i.seq
             WHERE i.deleted_at_ms IS NULL
               AND (length(trim(i.search_text)) > 0 OR length(trim(coalesce(i.title, ''))) > 0)",
        )?;
        let mut rows = stmt.query([])?;
        let mut stats = VectorStats {
            dim,
            ..Default::default()
        };
        while let Some(row) = rows.next()? {
            let title: Option<String> = row.get(0)?;
            let search_text = lossy_text(row, 1)?;
            let embed_input = embed_input_for_item(title.as_deref(), &search_text);
            if embed_input.is_empty() {
                continue;
            }
            stats.total_eligible += 1;
            let text_hash = embed_text_hash(&embed_input);
            let v_hash: Option<String> = row.get(2)?;
            let v_model: Option<String> = row.get(3)?;
            let v_version: Option<String> = row.get(4)?;
            let v_dim: Option<i64> = row.get(5)?;
            let v_len: Option<i64> = row.get(6)?;

            if let Some(len) = v_len {
                stats.bytes_stored += u64::try_from(len.max(0)).unwrap_or(0);
            }
            let is_current = v_model.as_deref() == Some(model_name)
                && v_version.as_deref() == Some(model_version)
                && v_dim == Some(dim_i64)
                && v_hash.as_deref() == Some(text_hash.as_str());
            if is_current {
                stats.indexed_current_model += 1;
            } else {
                stats.pending += 1;
                if v_hash.is_some() {
                    stats.indexed_other_model += 1;
                }
            }
        }
        Ok(stats)
    }

    /// Deletes cached embeddings from `item_vectors`, optionally restricted to one model.
    pub fn clear_vector_cache(
        &mut self,
        only_model: Option<(&str, &str)>,
    ) -> Result<usize, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let deleted = match only_model {
            Some((model_name, model_version)) => tx
                .prepare_cached(
                    "DELETE FROM item_vectors WHERE model_name = ?1 AND model_version = ?2",
                )?
                .execute(params![model_name, model_version])?,
            None => tx.prepare_cached("DELETE FROM item_vectors")?.execute([])?,
        };
        if deleted > 0 {
            bump_vector_generation_in_tx(&tx)?;
        }
        tx.commit()?;
        Ok(deleted)
    }

    /// Records a local `search_miss` event pairing `query` with the clip the user later picked.
    ///
    /// Returns `Ok(false)` when `query` is empty after trimming. Truncates cleanly to 256 chars.
    pub fn record_search_miss(
        &self,
        query: &str,
        item_id: ItemId,
        at_ms: u64,
    ) -> Result<bool, StoreError> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Ok(false);
        }
        let capped: String = trimmed.chars().take(MAX_SEARCH_MISS_QUERY_CHARS).collect();
        let id_str = item_id.to_string();
        record_event_in_tx(
            &self.conn,
            at_ms,
            Some(&id_str),
            EVENT_KIND_SEARCH_MISS,
            None,
            None,
            Some(&capped),
        )?;
        Ok(true)
    }

    /// Lists up to `limit` newest `search_miss` pairs joined against active non-deleted items so
    /// erased clips are never surfaced for auditioning.
    pub fn list_search_misses(&self, limit: usize) -> Result<Vec<SearchMissPair>, StoreError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut stmt = self.conn.prepare_cached(
            "SELECT e.seq, e.at_ms, e.detail, e.item_id
             FROM clip_events e
             INNER JOIN items i ON i.id = e.item_id
             WHERE e.kind = ?1
               AND i.deleted_at_ms IS NULL
               AND e.detail IS NOT NULL
               AND length(trim(e.detail)) > 0
             ORDER BY e.at_ms DESC, e.seq DESC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(
            params![
                EVENT_KIND_SEARCH_MISS,
                i64::try_from(limit).unwrap_or(i64::MAX)
            ],
            |r| {
                let seq: i64 = r.get(0)?;
                let at_ms = u64::try_from(r.get::<_, i64>(1)?.max(0)).unwrap_or(0);
                let query = lossy_text(r, 2)?;
                let item_raw = lossy_text(r, 3)?;
                Ok((seq, at_ms, query, item_raw))
            },
        )?;
        let mut out = Vec::new();
        for row in rows {
            let (seq, at_ms, query, item_raw) = row?;
            if let Ok(item_id) = ItemId::from_str(&item_raw) {
                out.push(SearchMissPair {
                    seq,
                    at_ms,
                    query,
                    item_id,
                });
            }
        }
        Ok(out)
    }

    /// Prunes local `search_miss` rows strictly older than `cutoff_ms` (e.g. 90-day retention).
    pub fn prune_old_search_misses(&self, cutoff_ms: u64) -> Result<usize, StoreError> {
        let deleted = self
            .conn
            .prepare_cached("DELETE FROM clip_events WHERE kind = ?1 AND at_ms < ?2")?
            .execute(params![EVENT_KIND_SEARCH_MISS, to_i64(cutoff_ms)])?;
        Ok(deleted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{browser, capture, erase, files_containing, open, text};
    use shelf_core::{Clock, FakeClock};

    fn make_unit_basis(dim: usize, hot: usize) -> Vec<f32> {
        let mut v = vec![0.0f32; dim];
        v[hot] = 1.0;
        v
    }

    #[test]
    fn quantise_int8_slices_mrl_normalises_and_rejects_invalid() {
        let full = vec![3.0f32, 4.0, 0.0, 0.0];
        let (scale, bytes) = quantise_int8(&full, 2).unwrap();
        assert!(scale > 0.0 && scale.is_finite());
        assert_eq!(bytes.len(), 2);
        let q0 = bytes[0] as i8;
        let q1 = bytes[1] as i8;
        assert!((q0 as f32 * scale - 0.6).abs() < 0.02);
        assert!((q1 as f32 * scale - 0.8).abs() < 0.02);

        assert!(quantise_int8(&[], 4).is_err());
        assert!(quantise_int8(&[1.0, f32::NAN], 2).is_err());
        assert!(quantise_int8(&[1.0, f32::INFINITY], 2).is_err());
        assert!(quantise_int8(&[0.0, 0.0, 0.0], 3).is_err());
    }

    #[test]
    fn embed_input_combines_title_and_truncates_on_char_boundary() {
        assert_eq!(
            embed_input_for_item(Some("  Invoice "), " total due "),
            "Invoice\ntotal due"
        );
        assert_eq!(embed_input_for_item(None, "  only body  "), "only body");
        assert_eq!(embed_input_for_item(Some("Title"), "   "), "Title");

        let huge = "é".repeat(MAX_EMBED_INPUT_BYTES);
        let bounded = embed_input_for_item(Some("T"), &huge);
        assert!(bounded.len() <= MAX_EMBED_INPUT_BYTES);
        assert!(bounded.starts_with("T\n"));
    }

    #[test]
    fn vector_round_trip_search_stats_stale_guard_and_clear() {
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_586_000_000);
        let mut store = open(dir.path(), "mac");

        let c1 = capture(
            &mut store,
            &[vec![text("quarterly invoice receipt")]],
            Some(&browser()),
            &clock,
        );
        clock.advance(1_000);
        let c2 = capture(
            &mut store,
            &[vec![text("rust async runtime debugging")]],
            Some(&browser()),
            &clock,
        );

        let pending = store
            .list_unindexed_vectors("embeddinggemma-2-q4", "v1", 64, None, 10)
            .unwrap();
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0].item_id, c2.id);
        assert_eq!(pending[1].item_id, c1.id);

        // Cursor advances strictly past c2.
        let page2 = store
            .list_unindexed_vectors(
                "embeddinggemma-2-q4",
                "v1",
                64,
                Some(pending[0].recency),
                10,
            )
            .unwrap();
        assert_eq!(page2.len(), 1);
        assert_eq!(page2[0].item_id, c1.id);

        // Stale hash is refused cleanly.
        let (s1, v1) = quantise_int8(&make_unit_basis(64, 0), 64).unwrap();
        assert!(
            !store
                .set_item_vector(
                    c1.id,
                    "stale-hash",
                    "embeddinggemma-2-q4",
                    "v1",
                    64,
                    s1,
                    &v1,
                    clock.now_unix_ms()
                )
                .unwrap()
        );

        // Store vectors for both clips.
        assert!(
            store
                .set_item_vector(
                    c1.id,
                    &pending[1].text_hash,
                    "embeddinggemma-2-q4",
                    "v1",
                    64,
                    s1,
                    &v1,
                    clock.now_unix_ms()
                )
                .unwrap()
        );
        let (s2, v2) = quantise_int8(&make_unit_basis(64, 1), 64).unwrap();
        assert!(
            store
                .set_item_vector(
                    c2.id,
                    &pending[0].text_hash,
                    "embeddinggemma-2-q4",
                    "v1",
                    64,
                    s2,
                    &v2,
                    clock.now_unix_ms()
                )
                .unwrap()
        );

        let stats = store.vector_stats("embeddinggemma-2-q4", "v1", 64).unwrap();
        assert_eq!(stats.total_eligible, 2);
        assert_eq!(stats.indexed_current_model, 2);
        assert_eq!(stats.pending, 0);
        assert_eq!(stats.bytes_stored, 128);

        // Changing title invalidates text_hash so clip becomes pending again.
        store
            .set_title(c1.id, Some("Updated Title".to_owned()), &clock)
            .unwrap();
        let pending_after_title = store
            .list_unindexed_vectors("embeddinggemma-2-q4", "v1", 64, None, 10)
            .unwrap();
        assert_eq!(pending_after_title.len(), 1);
        assert_eq!(pending_after_title[0].item_id, c1.id);

        // VectorIndex search ranks exact orthogonal match cleanly and respects exclude.
        let index = VectorIndex::load_active(&store, None, None)
            .unwrap()
            .unwrap();
        assert_eq!(index.len(), 2);
        assert_eq!(index.dim(), 64);
        assert!(index.heap_bytes() > 0);
        let hits = index.search(&make_unit_basis(64, 0), 5, 0.5, &HashSet::new());
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].item_id, c1.id);
        assert!(hits[0].score > 0.98);

        let mut excl = HashSet::new();
        excl.insert(c1.id);
        assert!(
            index
                .search(&make_unit_basis(64, 0), 5, 0.5, &excl)
                .is_empty()
        );

        let cleared = store
            .clear_vector_cache(Some(("embeddinggemma-2-q4", "v1")))
            .unwrap();
        assert_eq!(cleared, 2);
        assert!(
            VectorIndex::load_active(&store, None, None)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn erase_scrubs_vector_bytes_from_every_file() {
        const CANARY: &[u8; 32] = b"VECCANARY_Z8P4M2_UNIQUE_32BYTES!";
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_586_000_000);
        let mut store = open(dir.path(), "mac");

        for i in 0..20 {
            clock.advance(1_000);
            capture(
                &mut store,
                &[vec![text(&format!("neighbor clip {i} filler text"))]],
                Some(&browser()),
                &clock,
            );
        }
        clock.advance(1_000);
        let target = capture(
            &mut store,
            &[vec![text("secret vector clip payload")]],
            Some(&browser()),
            &clock,
        );
        for i in 20..40 {
            clock.advance(1_000);
            capture(
                &mut store,
                &[vec![text(&format!("neighbor clip {i} trailing filler"))]],
                Some(&browser()),
                &clock,
            );
        }

        let pending = store
            .list_unindexed_vectors("m", "v1", 64, None, 50)
            .unwrap();
        let entry = pending.iter().find(|p| p.item_id == target.id).unwrap();
        let mut raw_vec = vec![0x5Au8; 64];
        raw_vec[..32].copy_from_slice(CANARY);
        assert!(
            store
                .set_item_vector(
                    target.id,
                    &entry.text_hash,
                    "m",
                    "v1",
                    64,
                    0.01,
                    &raw_vec,
                    clock.now_unix_ms()
                )
                .unwrap()
        );

        let before = files_containing(dir.path(), &[CANARY.to_vec()]);
        assert!(!before.is_empty(), "canary should be present before erase");

        erase(&mut store, target.id, &clock);

        let after = files_containing(dir.path(), &[CANARY.to_vec()]);
        assert!(
            after.is_empty(),
            "vector canary still present in files after erase: {after:?}"
        );
    }

    #[test]
    fn search_misses_skip_erased_items_and_prune_by_age() {
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_586_000_000);
        let mut store = open(dir.path(), "mac");

        let keep = capture(
            &mut store,
            &[vec![text("deploy checklist staging")]],
            Some(&browser()),
            &clock,
        );
        clock.advance(1_000);
        let gone = capture(
            &mut store,
            &[vec![text("temporary api docs")]],
            Some(&browser()),
            &clock,
        );

        assert!(!store.record_search_miss("   ", keep.id, 100).unwrap());
        assert!(
            store
                .record_search_miss("release runbook", keep.id, 100)
                .unwrap()
        );
        assert!(
            store
                .record_search_miss("release runbook", keep.id, 500)
                .unwrap()
        );
        assert!(
            store
                .record_search_miss("auth guide", gone.id, 600)
                .unwrap()
        );

        let all = store.list_search_misses(10).unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].item_id, gone.id);

        // Erasing hides its miss pairs immediately.
        erase(&mut store, gone.id, &clock);
        let active = store.list_search_misses(10).unwrap();
        assert_eq!(active.len(), 2);
        assert!(active.iter().all(|p| p.item_id == keep.id));

        // Pruning drops only entries strictly older than cutoff.
        let pruned = store.prune_old_search_misses(200).unwrap();
        assert_eq!(pruned, 1);
        let remaining = store.list_search_misses(10).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].at_ms, 500);
    }

    #[test]
    fn vector_dim_validation_title_only_revision_and_remove_ids() {
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_586_000_000);
        let mut store = open(dir.path(), "mac");

        assert_eq!(store.vector_revision().unwrap(), (0, 0));

        // Capture a title-only item (empty search_text, non-empty title).
        let c1 = capture(
            &mut store,
            &[vec![text("first clip body")]],
            Some(&browser()),
            &clock,
        );
        clock.advance(1_000);
        let c2 = capture(
            &mut store,
            &[vec![text("second clip body")]],
            Some(&browser()),
            &clock,
        );
        clock.advance(1_000);
        let c3 = capture(
            &mut store,
            &[vec![text("third clip body")]],
            Some(&browser()),
            &clock,
        );
        store
            .conn
            .execute(
                "UPDATE items SET search_text = '', title = 'Only Title' WHERE id = ?1",
                params![c1.id.to_string()],
            )
            .unwrap();

        let stats = store.vector_stats("m", "v1", 64).unwrap();
        assert_eq!(stats.total_eligible, 3);
        let pending = store
            .list_unindexed_vectors("m", "v1", 64, None, 10)
            .unwrap();
        assert_eq!(pending.len(), 3);
        assert!(
            pending
                .iter()
                .any(|p| p.item_id == c1.id && p.embed_input == "Only Title")
        );

        // Invalid dimensions rejected cleanly in set_item_vector.
        let small = vec![0x01u8; 16];
        assert!(
            store
                .set_item_vector(
                    c1.id,
                    &pending[0].text_hash,
                    "m",
                    "v1",
                    16,
                    0.01,
                    &small,
                    100
                )
                .is_err()
        );
        let huge = vec![0x01u8; (MAX_VECTOR_DIM as usize) + 1];
        assert!(
            store
                .set_item_vector(
                    c1.id,
                    &pending[0].text_hash,
                    "m",
                    "v1",
                    MAX_VECTOR_DIM + 1,
                    0.01,
                    &huge,
                    100
                )
                .is_err()
        );

        // Insert 3 distinct orthogonal vectors.
        for (hot, item_id) in [(0usize, c1.id), (1usize, c2.id), (2usize, c3.id)] {
            let p = pending.iter().find(|p| p.item_id == item_id).unwrap();
            let (scale, vec) = quantise_int8(&make_unit_basis(64, hot), 64).unwrap();
            let ts = clock.advance(500);
            assert!(
                store
                    .set_item_vector(item_id, &p.text_hash, "m", "v1", 64, scale, &vec, ts)
                    .unwrap()
            );
        }

        let (count, stamp_after_insert) = store.vector_revision().unwrap();
        assert_eq!(count, 3);
        assert_ne!(stamp_after_insert, 0);
        let gen_after_insert = store.vector_generation().unwrap();
        assert_eq!(gen_after_insert, 3);

        // In-place replacement with the exact same timestamp bumps revision and generation.
        let p1 = pending.iter().find(|p| p.item_id == c1.id).unwrap();
        let (scale_rep, vec_rep) = quantise_int8(&make_unit_basis(64, 5), 64).unwrap();
        let same_ts = clock.now_unix_ms();
        assert!(
            store
                .set_item_vector(
                    c1.id,
                    &p1.text_hash,
                    "m",
                    "v2",
                    64,
                    scale_rep,
                    &vec_rep,
                    same_ts
                )
                .unwrap()
        );
        let (count_rep, stamp_rep) = store.vector_revision().unwrap();
        assert_eq!(count_rep, 3);
        assert_ne!(stamp_rep, stamp_after_insert);
        assert_eq!(store.vector_generation().unwrap(), gen_after_insert + 1);

        // Hiding and restoring an item changes active count in vector_revision immediately.
        store
            .conn
            .execute(
                "UPDATE items SET deleted_at_ms = ?1 WHERE id = ?2",
                params![to_i64(same_ts), c2.id.to_string()],
            )
            .unwrap();
        let (count_hidden, _) = store.vector_revision().unwrap();
        assert_eq!(count_hidden, 2);
        store
            .conn
            .execute(
                "UPDATE items SET deleted_at_ms = NULL WHERE id = ?1",
                params![c2.id.to_string()],
            )
            .unwrap();
        let (count_restored, _) = store.vector_revision().unwrap();
        assert_eq!(count_restored, 3);

        // Restore c1 to ("m", "v1") with basis 0 before VectorIndex checks.
        let (scale0, vec0) = quantise_int8(&make_unit_basis(64, 0), 64).unwrap();
        assert!(
            store
                .set_item_vector(c1.id, &p1.text_hash, "m", "v1", 64, scale0, &vec0, same_ts)
                .unwrap()
        );
        assert_eq!(store.vector_generation().unwrap(), gen_after_insert + 2);

        // Out-of-bounds dim row is skipped by load_active.
        let mut index = VectorIndex::load_active(&store, Some("m"), Some("v1"))
            .unwrap()
            .unwrap();
        assert_eq!(index.len(), 3);

        // Remove the middle item (c2) and verify c1/c3 remain aligned with their vectors.
        assert_eq!(index.remove_ids(&[c2.id]), 1);
        assert_eq!(index.remove_ids(&[c2.id]), 0);
        assert_eq!(index.len(), 2);
        assert_eq!(index.ids.len(), 2);
        assert_eq!(index.scales.len(), 2);
        assert_eq!(index.vecs.len(), 2 * 64);

        let h0 = index.search(&make_unit_basis(64, 0), 5, 0.5, &HashSet::new());
        assert_eq!(h0.len(), 1);
        assert_eq!(h0[0].item_id, c1.id);
        let h2 = index.search(&make_unit_basis(64, 2), 5, 0.5, &HashSet::new());
        assert_eq!(h2.len(), 1);
        assert_eq!(h2[0].item_id, c3.id);
        assert!(
            index
                .search(&make_unit_basis(64, 1), 5, 0.5, &HashSet::new())
                .is_empty()
        );

        // Clearing the vector cache bumps generation and drops active count.
        let cleared = store.clear_vector_cache(Some(("m", "v1"))).unwrap();
        assert_eq!(cleared, 3);
        assert_eq!(store.vector_generation().unwrap(), gen_after_insert + 3);
        assert_eq!(store.vector_revision().unwrap().0, 0);
    }

    #[test]
    fn item_matches_query_covers_all_non_text_predicates() {
        use shelf_core::LocalTime;
        use shelf_protocol::{
            CodeLanguage, CodeMeta, ContentHash, ContentKind, DeviceId, ItemDetails,
            RepresentationMeta, SourceAppMeta,
        };

        let base_item = ClipItem {
            id: ItemId::from_unix_ms(1_766_586_000_000, [9; 10]),
            created_at_ms: 1_000,
            updated_at_ms: 5_000,
            origin_device: DeviceId::new("ed25519:macbook-pro"),
            kind: ContentKind::Code,
            details: ItemDetails::Code(CodeMeta {
                language: CodeLanguage::Rust,
                line_count: 1,
                char_count: 10,
            }),
            title: Some("snippet".to_owned()),
            preview_text: "fn main()".to_owned(),
            search_text: "fn main()".to_owned(),
            content_hash: ContentHash([0; 32]),
            source_app: Some(SourceAppMeta {
                bundle_id: "dev.zed.Zed".to_owned(),
                name: "Zed".to_owned(),
                accent_argb: None,
                icon_hash: None,
            }),
            source_url: Some("https://gist.github.com/user/abc".to_owned()),
            representations: vec![RepresentationMeta {
                uti: "public.utf8-plain-text".to_owned(),
                mime: "text/plain".to_owned(),
                blob_hash: ContentHash([1; 32]),
                byte_size: 9,
                item_index: 0,
            }],
            is_saved: true,
            is_local_only: false,
            deleted_at_ms: None,
        };

        let utc_zero = |_: i64| 0i64;
        let local = LocalTime {
            now_ms: 10_000,
            utc_offset_at: &utc_zero,
        };

        // Positive matches across every predicate.
        assert!(item_matches_query(&base_item, &ParsedQuery::parse("")));
        assert!(item_matches_query(
            &base_item,
            &ParsedQuery::parse("type:code")
        ));
        assert!(item_matches_query(
            &base_item,
            &ParsedQuery::parse("lang:rust")
        ));
        assert!(item_matches_query(
            &base_item,
            &ParsedQuery::parse("app:zed")
        ));
        assert!(item_matches_query(
            &base_item,
            &ParsedQuery::parse("site:github.com")
        ));
        assert!(item_matches_query(
            &base_item,
            &ParsedQuery::parse("device:macbook")
        ));
        assert!(item_matches_query(
            &base_item,
            &ParsedQuery::parse("is:saved")
        ));
        assert!(item_matches_query(
            &base_item,
            &ParsedQuery::parse("from:me")
        ));
        assert!(item_matches_query(
            &base_item,
            &ParsedQuery::parse("has:page")
        ));
        assert!(item_matches_query(
            &base_item,
            &ParsedQuery::parse("is:away")
        ));
        assert!(item_matches_query(
            &base_item,
            &ParsedQuery::parse_local("after:1970-01-01", &local)
        ));
        let mut q_after = ParsedQuery {
            after_ms: Some(5_000),
            ..Default::default()
        };
        assert!(item_matches_query(&base_item, &q_after));
        q_after.after_ms = Some(5_001);
        assert!(!item_matches_query(&base_item, &q_after));

        let mut q_before = ParsedQuery {
            before_ms: Some(5_001),
            ..Default::default()
        };
        assert!(item_matches_query(&base_item, &q_before));
        q_before.before_ms = Some(5_000);
        assert!(!item_matches_query(&base_item, &q_before));

        // Negative mismatches across predicates.
        assert!(!item_matches_query(
            &base_item,
            &ParsedQuery::parse("type:image")
        ));
        assert!(!item_matches_query(
            &base_item,
            &ParsedQuery::parse("lang:python")
        ));
        assert!(!item_matches_query(
            &base_item,
            &ParsedQuery::parse("app:safari")
        ));
        assert!(!item_matches_query(
            &base_item,
            &ParsedQuery::parse("site:gitlab.com")
        ));
        assert!(!item_matches_query(
            &base_item,
            &ParsedQuery::parse("device:linux")
        ));
        assert!(!item_matches_query(
            &base_item,
            &ParsedQuery::parse("from:agent")
        ));
        assert!(!item_matches_query(
            &base_item,
            &ParsedQuery::parse("is:other")
        ));

        let mut unsaved = base_item.clone();
        unsaved.is_saved = false;
        assert!(!item_matches_query(
            &unsaved,
            &ParsedQuery::parse("is:saved")
        ));
        let q_recent = ParsedQuery {
            recent_or_saved_after_ms: Some(6_000),
            ..Default::default()
        };
        assert!(item_matches_query(&base_item, &q_recent));
        assert!(!item_matches_query(&unsaved, &q_recent));

        let mut no_page = base_item.clone();
        no_page.source_url = None;
        no_page.representations.clear();
        assert!(!item_matches_query(
            &no_page,
            &ParsedQuery::parse("has:page")
        ));
        assert!(!item_matches_query(
            &no_page,
            &ParsedQuery::parse("site:github.com")
        ));
        assert!(!item_matches_query(
            &no_page,
            &ParsedQuery::parse("is:away")
        ));

        let mut agent_item = base_item;
        agent_item.source_app = Some(SourceAppMeta {
            bundle_id: "agent.codex".to_owned(),
            name: "Codex".to_owned(),
            accent_argb: None,
            icon_hash: None,
        });
        assert!(item_matches_query(
            &agent_item,
            &ParsedQuery::parse("from:agent")
        ));
        assert!(!item_matches_query(
            &agent_item,
            &ParsedQuery::parse("from:me")
        ));
    }
}
