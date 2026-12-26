//! Embedding orchestration, meaning search, and search-miss audition loop.
//!
//! Always compiled with zero ML dependencies; concrete ONNX inference lives in `embed_onnx.rs`
//! behind `--features embed-onnx`.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use shelf_core::{Clock, ParsedQuery};
use shelf_protocol::{ClipItem, ItemId};
use shelf_store::{ShelfStore, VectorIndex, VectorPendingClip, quantise_int8};

use crate::{SenseError, WarmReport, notify_shelf_sock};

/// Task prompt prefix prepended to search queries for `EmbeddingGemma 2`.
pub const QUERY_PREFIX: &str = "task: search result | query: ";
/// Document prefix prepended to indexed clip text for `EmbeddingGemma 2`.
pub const DOC_PREFIX: &str = "title: none | text: ";
/// Default model identifier stored in `item_vectors.model_name`.
pub const DEFAULT_EMBED_MODEL_NAME: &str = "embeddinggemma-2-q4";
/// Default model revision stored in `item_vectors.model_version`.
pub const DEFAULT_EMBED_MODEL_VERSION: &str = "v1";
/// Minimum pair count required before an audition verdict is eligible for promotion.
pub const AUDITION_MIN_PAIRS: usize = 50;
/// Minimum Hit@8 lift over exact/prefix FTS required by the promotion bar (+15 percentage points).
pub const AUDITION_MIN_LIFT_AT_8: f64 = 0.15;

/// Pluggable text embedding backend abstraction.
pub trait EmbedBackend {
    /// Stable model identifier persisted in `item_vectors.model_name`.
    fn model_name(&self) -> &str;
    /// Stable model revision persisted in `item_vectors.model_version`.
    fn model_version(&self) -> &str;
    /// Native output embedding dimension (e.g. `768` for `EmbeddingGemma 2`).
    fn native_dim(&self) -> u16;
    /// Encodes a batch of already-prefixed document strings into float vectors.
    fn embed_documents(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, SenseError>;
    /// Encodes a single raw query string (implementations apply [`QUERY_PREFIX`]).
    fn embed_query(&self, query: &str) -> Result<Vec<f32>, SenseError>;
    /// Warms up the backend so subsequent queries avoid first-run session load latency.
    fn warm(&self) -> Result<WarmReport, SenseError>;
}

/// Summary of an `embed` indexing pass.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmbedRunSummary {
    pub backend: String,
    pub model_name: String,
    pub model_version: String,
    pub dim: u16,
    pub processed: usize,
    pub indexed: usize,
    pub failed: usize,
    pub skipped_stale: usize,
    pub dry_run: bool,
    pub notified_app: bool,
}

/// Compact representation of an exact or meaning search hit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchHitView {
    pub item_id: ItemId,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub preview: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score: Option<f32>,
}

impl SearchHitView {
    fn from_item(item: &ClipItem, score: Option<f32>) -> Self {
        let preview_raw = item.search_text.replace('\n', " ");
        let trimmed = preview_raw.trim();
        let preview = if trimmed.len() <= 160 {
            trimmed.to_owned()
        } else {
            format!(
                "{}…",
                trimmed[..trimmed.floor_char_boundary(160)].trim_end()
            )
        };
        Self {
            item_id: item.id,
            kind: item.kind.as_str().to_owned(),
            title: item.title.clone(),
            preview,
            score,
        }
    }
}

/// Combined exact FTS + semantic meaning search report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MeaningSearchReport {
    pub query: String,
    pub model_name: String,
    pub model_version: String,
    pub vector_count: usize,
    pub search_ms: f64,
    pub exact_hits: Vec<SearchHitView>,
    pub meaning_hits: Vec<SearchHitView>,
}

/// Evaluation comparing exact/prefix FTS against semantic `VectorIndex` on recorded search misses.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuditionReport {
    pub model_name: String,
    pub model_version: String,
    pub vector_count: usize,
    pub pairs: usize,
    pub fts_hit_at_8: f64,
    pub meaning_hit_at_8: f64,
    pub lift_at_8: f64,
    pub abs_lift_at_8: i64,
    pub fts_mrr: f64,
    pub meaning_mrr: f64,
    pub meets_min_pairs_50: bool,
    pub meets_promotion_bar: bool,
}

/// Indexes pending active clips into `item_vectors` using cursor pagination and `attempted`
/// deduplication so stale or failing rows never loop infinitely.
#[expect(
    clippy::too_many_arguments,
    reason = "explicit parameters keep unit tests deterministic without config structs"
)]
pub fn run_embed_pass(
    store: &mut ShelfStore,
    data_dir: &Path,
    backend: &dyn EmbedBackend,
    backend_label: &str,
    dim: u16,
    limit: Option<usize>,
    batch_size: usize,
    dry_run: bool,
    clock: &dyn Clock,
) -> Result<EmbedRunSummary, SenseError> {
    let model_name = backend.model_name().to_owned();
    let model_version = backend.model_version().to_owned();
    let max_items = limit.unwrap_or(usize::MAX);
    let batch = batch_size.max(1);
    let mut summary = EmbedRunSummary {
        backend: backend_label.to_owned(),
        model_name: model_name.clone(),
        model_version: model_version.clone(),
        dim,
        dry_run,
        ..Default::default()
    };

    if dry_run {
        let pending =
            store.list_unindexed_vectors(&model_name, &model_version, dim, None, max_items)?;
        summary.processed = pending.len();
        return Ok(summary);
    }

    let mut before_recency: Option<i64> = None;
    let mut attempted: HashSet<ItemId> = HashSet::new();
    let mut committed_any = false;

    while summary.processed < max_items {
        let want = batch.min(max_items - summary.processed);
        let pending =
            store.list_unindexed_vectors(&model_name, &model_version, dim, before_recency, want)?;
        if pending.is_empty() {
            break;
        }
        before_recency = pending.last().map(|p| p.recency);

        let batch_items: Vec<VectorPendingClip> = pending
            .into_iter()
            .filter(|item| attempted.insert(item.item_id))
            .collect();
        if batch_items.is_empty() {
            continue;
        }
        summary.processed += batch_items.len();

        let texts: Vec<String> = batch_items
            .iter()
            .map(|item| format!("{DOC_PREFIX}{}", item.embed_input))
            .collect();
        let vectors = backend.embed_documents(&texts)?;
        if vectors.len() != batch_items.len() {
            return Err(SenseError::Backend(format!(
                "expected {} embedding vectors, got {}",
                batch_items.len(),
                vectors.len()
            )));
        }

        for (item, vec) in batch_items.into_iter().zip(vectors) {
            let Ok((scale, bytes)) = quantise_int8(&vec, usize::from(dim)) else {
                summary.failed += 1;
                continue;
            };
            let stored = store.set_item_vector(
                item.item_id,
                &item.text_hash,
                &model_name,
                &model_version,
                dim,
                scale,
                &bytes,
                clock.now_unix_ms(),
            )?;
            if stored {
                summary.indexed += 1;
                committed_any = true;
            } else {
                summary.skipped_stale += 1;
            }
        }
    }

    if committed_any {
        summary.notified_app = notify_shelf_sock(data_dir);
    }
    Ok(summary)
}

/// Runs exact FTS search first, then appends semantic `VectorIndex` matches not already present.
#[expect(
    clippy::disallowed_methods,
    reason = "home(time): measures query latency for diagnostic output"
)]
pub fn run_meaning_search(
    store: &ShelfStore,
    backend: &dyn EmbedBackend,
    query: &str,
    limit: usize,
    min_score: f32,
) -> Result<MeaningSearchReport, SenseError> {
    let start = Instant::now();
    let model_name = backend.model_name().to_owned();
    let model_version = backend.model_version().to_owned();

    let fts = store.search(&ParsedQuery::parse(query), limit, 0)?;
    let mut exclude = HashSet::with_capacity(fts.items.len());
    let mut exact_hits = Vec::with_capacity(fts.items.len());
    for item in &fts.items {
        exclude.insert(item.id);
        exact_hits.push(SearchHitView::from_item(item, None));
    }

    let index = VectorIndex::load_active(store, Some(&model_name), Some(&model_version))?;
    let (vector_count, meaning_hits) = match index {
        Some(idx) if !query.trim().is_empty() && limit > 0 => {
            let q_vec = backend.embed_query(query)?;
            let raw_hits = idx.search(&q_vec, limit, min_score, &exclude);
            let mut views = Vec::with_capacity(raw_hits.len());
            for hit in raw_hits {
                if let Some(item) = store.get_item(hit.item_id)? {
                    views.push(SearchHitView::from_item(&item, Some(hit.score)));
                }
            }
            (idx.len(), views)
        }
        Some(idx) => (idx.len(), Vec::new()),
        None => (0, Vec::new()),
    };

    Ok(MeaningSearchReport {
        query: query.to_owned(),
        model_name,
        model_version,
        vector_count,
        search_ms: start.elapsed().as_secs_f64() * 1000.0,
        exact_hits,
        meaning_hits,
    })
}

/// Evaluates exact/prefix FTS vs semantic `VectorIndex` on recorded `search_miss` pairs.
pub fn run_audition(
    store: &ShelfStore,
    backend: &dyn EmbedBackend,
    limit: usize,
) -> Result<AuditionReport, SenseError> {
    let model_name = backend.model_name().to_owned();
    let model_version = backend.model_version().to_owned();
    let pairs = store.list_search_misses(limit)?;
    let index = VectorIndex::load_active(store, Some(&model_name), Some(&model_version))?;
    let vector_count = index.as_ref().map_or(0, VectorIndex::len);

    if pairs.is_empty() {
        return Ok(AuditionReport {
            model_name,
            model_version,
            vector_count,
            pairs: 0,
            fts_hit_at_8: 0.0,
            meaning_hit_at_8: 0.0,
            lift_at_8: 0.0,
            abs_lift_at_8: 0,
            fts_mrr: 0.0,
            meaning_mrr: 0.0,
            meets_min_pairs_50: false,
            meets_promotion_bar: false,
        });
    }

    let mut query_cache: HashMap<String, Vec<f32>> = HashMap::new();
    let empty_exclude = HashSet::new();
    let mut fts_hits = 0usize;
    let mut meaning_hits = 0usize;
    let mut fts_rr_sum = 0.0f64;
    let mut meaning_rr_sum = 0.0f64;

    for pair in &pairs {
        let fts_page = store.search(&ParsedQuery::parse(&pair.query), 8, 0)?;
        if let Some(pos) = fts_page.items.iter().position(|it| it.id == pair.item_id) {
            fts_hits += 1;
            fts_rr_sum += 1.0 / ((pos + 1) as f64);
        }

        if let Some(ref idx) = index {
            let q_vec = if let Some(cached) = query_cache.get(&pair.query) {
                cached
            } else {
                let computed = backend.embed_query(&pair.query)?;
                query_cache.entry(pair.query.clone()).or_insert(computed)
            };
            let v_hits = idx.search(q_vec, 8, f32::NEG_INFINITY, &empty_exclude);
            if let Some(pos) = v_hits.iter().position(|h| h.item_id == pair.item_id) {
                meaning_hits += 1;
                meaning_rr_sum += 1.0 / ((pos + 1) as f64);
            }
        }
    }

    let n = pairs.len() as f64;
    let fts_hit_at_8 = fts_hits as f64 / n;
    let meaning_hit_at_8 = meaning_hits as f64 / n;
    let lift_at_8 = meaning_hit_at_8 - fts_hit_at_8;
    let abs_lift_at_8 = meaning_hits as i64 - fts_hits as i64;
    let fts_mrr = fts_rr_sum / n;
    let meaning_mrr = meaning_rr_sum / n;
    let meets_min_pairs_50 = pairs.len() >= AUDITION_MIN_PAIRS;
    let meets_promotion_bar = meets_min_pairs_50 && lift_at_8 >= AUDITION_MIN_LIFT_AT_8;

    Ok(AuditionReport {
        model_name,
        model_version,
        vector_count,
        pairs: pairs.len(),
        fts_hit_at_8,
        meaning_hit_at_8,
        lift_at_8,
        abs_lift_at_8,
        fts_mrr,
        meaning_mrr,
        meets_min_pairs_50,
        meets_promotion_bar,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use shelf_core::{FakeClock, PrivacyPolicy};
    use shelf_protocol::DeviceId;
    use shelf_store::{
        IngestOptions, IngestOutcome, RawRepresentation, StoreConfig, ingest_clipboard_items,
    };
    use std::cell::RefCell;

    struct MockEmbedBackend {
        dim: u16,
        doc_calls: RefCell<Vec<Vec<String>>>,
        query_calls: RefCell<Vec<String>>,
    }

    impl MockEmbedBackend {
        fn new(dim: u16) -> Self {
            Self {
                dim,
                doc_calls: RefCell::new(Vec::new()),
                query_calls: RefCell::new(Vec::new()),
            }
        }

        fn vec_for(&self, text: &str) -> Vec<f32> {
            let lower = text.to_ascii_lowercase();
            let mut v = vec![0.0f32; usize::from(self.dim)];
            if lower.contains("receipt") || lower.contains("invoice") || lower.contains("expense") {
                v[0] = 1.0;
            } else if lower.contains("rust")
                || lower.contains("compiler")
                || lower.contains("cargo")
            {
                v[1] = 1.0;
            } else {
                v[2] = 1.0;
            }
            v
        }
    }

    impl EmbedBackend for MockEmbedBackend {
        fn model_name(&self) -> &str {
            "mock-embed"
        }

        fn model_version(&self) -> &str {
            "v1"
        }

        fn native_dim(&self) -> u16 {
            self.dim
        }

        fn embed_documents(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, SenseError> {
            self.doc_calls.borrow_mut().push(texts.to_vec());
            Ok(texts.iter().map(|t| self.vec_for(t)).collect())
        }

        fn embed_query(&self, query: &str) -> Result<Vec<f32>, SenseError> {
            self.query_calls.borrow_mut().push(query.to_owned());
            Ok(self.vec_for(query))
        }

        fn warm(&self) -> Result<WarmReport, SenseError> {
            Ok(WarmReport {
                backend: "mock".to_owned(),
                model_name: "mock-embed".to_owned(),
                model_version: "v1".to_owned(),
                warmed: true,
                ms: 1.0,
            })
        }
    }

    fn open_store(dir: &Path) -> ShelfStore {
        ShelfStore::open(&StoreConfig::new(dir.to_path_buf()), DeviceId::new("mac")).unwrap()
    }

    fn add_text(store: &mut ShelfStore, clock: &FakeClock, body: &str) -> ClipItem {
        clock.advance(1_000);
        let outcome = ingest_clipboard_items(
            store,
            &[vec![RawRepresentation {
                uti: "public.utf8-plain-text".to_owned(),
                bytes: body.as_bytes().to_vec(),
            }]],
            None,
            &PrivacyPolicy::default(),
            &DeviceId::new("mac"),
            clock,
            &IngestOptions {
                defer_thumbnail: true,
                ..Default::default()
            },
        )
        .unwrap();
        match outcome {
            IngestOutcome::Stored { item, .. } => *item,
            other => panic!("expected stored text, got {other:?}"),
        }
    }

    #[test]
    fn embed_pass_prefixes_docs_is_idempotent_and_supports_meaning_search() {
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_586_000_000);
        let mut store = open_store(dir.path());
        let receipt = add_text(&mut store, &clock, "March hotel invoice for Dublin trip");
        let _rust = add_text(&mut store, &clock, "Rust compiler borrow checker note");

        let backend = MockEmbedBackend::new(64);
        let dry = run_embed_pass(
            &mut store,
            dir.path(),
            &backend,
            "mock",
            64,
            None,
            1,
            true,
            &clock,
        )
        .unwrap();
        assert!(dry.dry_run);
        assert_eq!(dry.processed, 2);
        assert!(backend.doc_calls.borrow().is_empty());

        let pass1 = run_embed_pass(
            &mut store,
            dir.path(),
            &backend,
            "mock",
            64,
            None,
            1,
            false,
            &clock,
        )
        .unwrap();
        assert_eq!(pass1.processed, 2);
        assert_eq!(pass1.indexed, 2);
        assert_eq!(pass1.failed, 0);
        assert!(
            backend
                .doc_calls
                .borrow()
                .iter()
                .flatten()
                .all(|t| t.starts_with(DOC_PREFIX))
        );

        let pass2 = run_embed_pass(
            &mut store,
            dir.path(),
            &backend,
            "mock",
            64,
            None,
            16,
            false,
            &clock,
        )
        .unwrap();
        assert_eq!(pass2.processed, 0);

        // Exact query "invoice" returns invoice in exact_hits and NOT duplicated in meaning_hits.
        let exact = run_meaning_search(&store, &backend, "invoice", 5, 0.25).unwrap();
        assert_eq!(exact.exact_hits.len(), 1);
        assert_eq!(exact.exact_hits[0].item_id, receipt.id);
        assert!(exact.meaning_hits.iter().all(|h| h.item_id != receipt.id));

        // Synonym query "expense" misses FTS but finds receipt via meaning search.
        let meaning = run_meaning_search(&store, &backend, "expense", 5, 0.25).unwrap();
        assert!(meaning.exact_hits.is_empty());
        assert_eq!(meaning.meaning_hits.len(), 1);
        assert_eq!(meaning.meaning_hits[0].item_id, receipt.id);
    }

    #[test]
    fn audition_computes_lift_mrr_and_promotion_bar() {
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_586_000_000);
        let mut store = open_store(dir.path());
        let receipt = add_text(&mut store, &clock, "March hotel invoice for Dublin trip");
        let rust = add_text(&mut store, &clock, "Rust compiler borrow checker note");

        let backend = MockEmbedBackend::new(64);
        run_embed_pass(
            &mut store,
            dir.path(),
            &backend,
            "mock",
            64,
            None,
            16,
            false,
            &clock,
        )
        .unwrap();

        assert!(
            store
                .record_search_miss("expense", receipt.id, clock.now_unix_ms())
                .unwrap()
        );
        assert!(
            store
                .record_search_miss("cargo", rust.id, clock.now_unix_ms())
                .unwrap()
        );

        let report = run_audition(&store, &backend, 100).unwrap();
        assert_eq!(report.pairs, 2);
        assert_eq!(report.fts_hit_at_8, 0.0);
        assert_eq!(report.meaning_hit_at_8, 1.0);
        assert!((report.lift_at_8 - 1.0).abs() < 1e-9);
        assert_eq!(report.abs_lift_at_8, 2);
        assert!((AUDITION_MIN_LIFT_AT_8 - 0.15).abs() < 1e-9);
        assert!(!report.meets_min_pairs_50);
        assert!(!report.meets_promotion_bar);
    }
}
