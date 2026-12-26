//! Native pure-safe Rust `EmbeddingGemma 2` ONNX backend (`--features embed-onnx`).
//!
//! Downloads `onnx/model_q4.onnx`, `onnx/model_q4.onnx_data`, and `tokenizer.json` lazily on first
//! use into `~/.cache/shelf-sense/embeddinggemma-2-ONNX/` (or reads from `SHELF_SENSE_EMBED_DIR`).
//! Runs on CPU with configurable intra-op threads (default 4, max 64) and drops back to 0 MiB when
//! `shelf-sense` exits.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use ort::session::{Session, SessionInputValue};
use ort::value::Tensor;
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;
use tokenizers::{PaddingParams, PaddingStrategy, Tokenizer, TruncationParams, TruncationStrategy};

use crate::embed::{EmbedBackend, QUERY_PREFIX};
use crate::{SenseError, WarmReport};

/// Model name persisted in `item_vectors.model_name`.
pub const MODEL_NAME: &str = "embeddinggemma-2-q4";
/// Model version persisted in `item_vectors.model_version`.
pub const MODEL_VERSION: &str = "v1";
/// Native embedding dimension output by `EmbeddingGemma 2`.
pub const NATIVE_DIM: u16 = 768;

const HF_BASE_URL: &str = "https://huggingface.co/onnx-community/embeddinggemma-2-ONNX/resolve/daa72c51243991dfcaf9f9137d2c573d8f7790c0";
const MODEL_FILE: &str = "onnx/model_q4.onnx";
const MODEL_SHA256: &str = "f9eeba97acddf139b8ee2ddf04bc30dceafa88de93fadf74d7644e0d61a477a9";
const MODEL_DATA_FILE: &str = "onnx/model_q4.onnx_data";
const MODEL_DATA_SHA256: &str = "c3975f2d1ab7a1878ae31a7d7a9b7804a827aff3800b60dfceafce21cac3df49";
const TOKENIZER_FILE: &str = "tokenizer.json";
const TOKENIZER_SHA256: &str = "4d777ef5bdc1aa36227abdfb77c3e49e7b9c892d16e1b6bda41c393504828be4";
const MAX_TOKENS: usize = 256;
const ONNX_SUB_BATCH: usize = 16;
const DEFAULT_INTRA_THREADS: usize = 4;
/// Maximum allowed CPU intra-op threads for ONNX Runtime inference.
pub const MAX_INTRA_THREADS: usize = 64;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const RECV_STALL_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_DOWNLOAD_BYTES: u64 = 512 * 1024 * 1024;

struct LoadedEmbedder {
    session: Session,
    tokenizer: Tokenizer,
    input_names: Vec<String>,
}

/// Lazy CPU `EmbeddingGemma 2` ONNX backend.
pub struct OnnxGemmaBackend {
    inner: Mutex<Option<LoadedEmbedder>>,
    intra_threads: usize,
}

impl std::fmt::Debug for OnnxGemmaBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let loaded = self
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some();
        f.debug_struct("OnnxGemmaBackend")
            .field("loaded", &loaded)
            .field("intra_threads", &self.intra_threads)
            .finish()
    }
}

impl Default for OnnxGemmaBackend {
    fn default() -> Self {
        Self::new()
    }
}

fn default_cache_dir() -> Result<PathBuf, SenseError> {
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME")
        && !xdg.trim().is_empty()
    {
        return Ok(PathBuf::from(xdg.trim())
            .join("shelf-sense")
            .join("embeddinggemma-2-ONNX"));
    }
    let home = std::env::var("HOME")
        .ok()
        .filter(|h| !h.trim().is_empty())
        .ok_or_else(|| {
            SenseError::Unavailable(
                "neither SHELF_SENSE_EMBED_DIR, XDG_CACHE_HOME, nor HOME is set".to_owned(),
            )
        })?;
    Ok(PathBuf::from(home)
        .join(".cache")
        .join("shelf-sense")
        .join("embeddinggemma-2-ONNX"))
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[usize::from(b >> 4)] as char);
        out.push(HEX[usize::from(b & 0x0f)] as char);
    }
    out
}

#[expect(
    clippy::disallowed_methods,
    reason = "streams up to 512 MiB model cache download atomically via NamedTempFile + sha256 + fsync + persist outside the clipboard store"
)]
fn download_file_atomic(url: &str, dest: &Path, expected_sha256: &str) -> Result<(), SenseError> {
    let parent = dest.parent().ok_or_else(|| {
        SenseError::Backend(format!(
            "destination path has no parent directory: {}",
            dest.display()
        ))
    })?;
    fs::create_dir_all(parent)?;
    let agent = ureq::Agent::config_builder()
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .timeout_recv_response(Some(CONNECT_TIMEOUT))
        .timeout_recv_body(Some(RECV_STALL_TIMEOUT))
        .build()
        .new_agent();
    let response = agent
        .get(url)
        .call()
        .map_err(|e| SenseError::Backend(format!("download failed for {url}: {e}")))?;
    let status = response.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(SenseError::Backend(format!(
            "HTTP {status} while downloading {url}"
        )));
    }

    let mut temp = NamedTempFile::new_in(parent)?;
    let mut reader = response.into_body().into_reader();
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut total: u64 = 0;

    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > MAX_DOWNLOAD_BYTES {
            return Err(SenseError::Backend(format!(
                "download exceeded {MAX_DOWNLOAD_BYTES} byte limit for {url}"
            )));
        }
        hasher.update(&buf[..n]);
        temp.as_file_mut().write_all(&buf[..n])?;
    }
    if total == 0 {
        return Err(SenseError::Backend(format!(
            "downloaded empty file from {url}"
        )));
    }
    let actual_sha256 = hex_lower(&hasher.finalize());
    if actual_sha256 != expected_sha256 {
        return Err(SenseError::Backend(format!(
            "SHA-256 mismatch for {url}: expected {expected_sha256}, got {actual_sha256}"
        )));
    }
    temp.as_file_mut().flush()?;
    temp.as_file().sync_all()?;
    temp.persist(dest).map_err(|e| SenseError::Io(e.error))?;
    Ok(())
}

fn resolve_model_files() -> Result<(PathBuf, PathBuf), SenseError> {
    let required: [(&str, &str); 3] = [
        (MODEL_FILE, MODEL_SHA256),
        (MODEL_DATA_FILE, MODEL_DATA_SHA256),
        (TOKENIZER_FILE, TOKENIZER_SHA256),
    ];
    if let Ok(explicit) = std::env::var("SHELF_SENSE_EMBED_DIR")
        && !explicit.trim().is_empty()
    {
        let base = PathBuf::from(explicit.trim());
        let missing: Vec<&str> = required
            .iter()
            .map(|(rel, _)| *rel)
            .filter(|rel| !base.join(rel).is_file())
            .collect();
        if !missing.is_empty() {
            return Err(SenseError::Unavailable(format!(
                "SHELF_SENSE_EMBED_DIR ({}) is missing required file(s): {}",
                base.display(),
                missing.join(", ")
            )));
        }
        return Ok((base.join(MODEL_FILE), base.join(TOKENIZER_FILE)));
    }

    let cache_dir = default_cache_dir()?;
    for (rel, sha256) in required {
        let dest = cache_dir.join(rel);
        if !dest.is_file() {
            let url = format!("{HF_BASE_URL}/{rel}");
            download_file_atomic(&url, &dest, sha256)?;
        }
    }
    Ok((cache_dir.join(MODEL_FILE), cache_dir.join(TOKENIZER_FILE)))
}

fn load_embedder(intra_threads: usize) -> Result<LoadedEmbedder, SenseError> {
    let (model_path, tokenizer_path) = resolve_model_files()?;
    let env = ort::init()
        .with_name("shelf-sense-embed")
        .with_telemetry(false)
        .build()
        .map_err(|e| SenseError::Backend(format!("ort init failed: {e}")))?;
    let session = Session::builder(&env)
        .map_err(|e| SenseError::Backend(format!("ort session builder failed: {e}")))?
        // Pin CPU EP explicitly: on macOS `ort`'s default `AutoDevicePolicy::MaxEfficiency`
        // auto-registers CoreML EP, which rejects EmbeddingGemma 2's empty `{0, 512}` multimodal
        // feature inputs (`video_features` / `image_features` / `audio_features`).
        .with_auto_device(ort::session::builder::AutoDevicePolicy::PreferCPU)
        .map_err(|e| SenseError::Backend(format!("ort PreferCPU device policy failed: {e}")))?
        .with_no_environment_execution_providers()
        .map_err(|e| SenseError::Backend(format!("ort disable env EPs failed: {e}")))?
        .with_execution_providers([ort::ep::CPU::default().build()])
        .map_err(|e| SenseError::Backend(format!("ort CPU EP config failed: {e}")))?
        .with_intra_threads(intra_threads)
        .map_err(|e| SenseError::Backend(format!("ort thread config failed: {e}")))?
        .commit_from_file(&model_path)
        .map_err(|e| {
            SenseError::Backend(format!(
                "failed to load ONNX model {}: {e}",
                model_path.display()
            ))
        })?;
    let input_names: Vec<String> = session
        .inputs()
        .iter()
        .map(|o| o.name().to_owned())
        .collect();

    let mut tokenizer = Tokenizer::from_file(&tokenizer_path).map_err(|e| {
        SenseError::Backend(format!(
            "failed to load tokenizer {}: {e}",
            tokenizer_path.display()
        ))
    })?;
    tokenizer
        .with_truncation(Some(TruncationParams {
            max_length: MAX_TOKENS,
            strategy: TruncationStrategy::LongestFirst,
            ..Default::default()
        }))
        .map_err(|e| SenseError::Backend(format!("tokenizer truncation setup failed: {e}")))?;
    tokenizer.with_padding(Some(PaddingParams {
        strategy: PaddingStrategy::BatchLongest,
        ..Default::default()
    }));

    Ok(LoadedEmbedder {
        session,
        tokenizer,
        input_names,
    })
}

fn run_encoded_batch(
    loaded: &mut LoadedEmbedder,
    texts: &[String],
) -> Result<Vec<Vec<f32>>, SenseError> {
    if texts.is_empty() {
        return Ok(Vec::new());
    }

    let encodings = loaded
        .tokenizer
        .encode_batch(texts.to_vec(), true)
        .map_err(|e| SenseError::Backend(format!("tokenization failed: {e}")))?;
    let bs = encodings.len();
    let seq_len = encodings
        .iter()
        .map(|e| e.get_ids().len())
        .max()
        .unwrap_or(0);
    if seq_len == 0 {
        return Err(SenseError::Backend(
            "tokenizer produced empty sequence".to_owned(),
        ));
    }

    let mut input_ids = vec![0i64; bs * seq_len];
    let mut attention_mask = vec![0i64; bs * seq_len];
    for (row, enc) in encodings.iter().enumerate() {
        let offset = row * seq_len;
        let ids = enc.get_ids();
        let mask = enc.get_attention_mask();
        for (col, (&id, &m)) in ids.iter().zip(mask.iter()).enumerate() {
            input_ids[offset + col] = i64::from(id);
            attention_mask[offset + col] = i64::from(m);
        }
    }

    let mut feeds: Vec<(String, SessionInputValue<'_>)> =
        Vec::with_capacity(loaded.input_names.len());
    for name in &loaded.input_names {
        match name.as_str() {
            "input_ids" => {
                let tensor = Tensor::<i64>::from_array(([bs, seq_len], input_ids.clone()))
                    .map_err(|e| SenseError::Backend(format!("input_ids tensor failed: {e}")))?;
                feeds.push((name.clone(), SessionInputValue::from(tensor)));
            }
            "attention_mask" => {
                let tensor = Tensor::<i64>::from_array(([bs, seq_len], attention_mask.clone()))
                    .map_err(|e| {
                        SenseError::Backend(format!("attention_mask tensor failed: {e}"))
                    })?;
                feeds.push((name.clone(), SessionInputValue::from(tensor)));
            }
            "token_type_ids" => {
                let tensor = Tensor::<i64>::from_array(([bs, seq_len], vec![0i64; bs * seq_len]))
                    .map_err(|e| {
                    SenseError::Backend(format!("token_type_ids tensor failed: {e}"))
                })?;
                feeds.push((name.clone(), SessionInputValue::from(tensor)));
            }
            "position_ids" => {
                let mut pos = Vec::with_capacity(bs * seq_len);
                for _ in 0..bs {
                    for c in 0..seq_len {
                        pos.push(i64::try_from(c).unwrap_or(0));
                    }
                }
                let tensor = Tensor::<i64>::from_array(([bs, seq_len], pos))
                    .map_err(|e| SenseError::Backend(format!("position_ids tensor failed: {e}")))?;
                feeds.push((name.clone(), SessionInputValue::from(tensor)));
            }
            "image_features" | "video_features" | "audio_features" => {
                let tensor = Tensor::<f32>::from_array(([0usize, 512usize], Vec::<f32>::new()))
                    .map_err(|e| SenseError::Backend(format!("{name} tensor failed: {e}")))?;
                feeds.push((name.clone(), SessionInputValue::from(tensor)));
            }
            _ => {}
        }
    }

    let outputs = loaded
        .session
        .run(feeds)
        .map_err(|e| SenseError::Backend(format!("ONNX inference failed: {e}")))?;

    let fallback_ref = if outputs.get("sentence_embedding").is_none() {
        outputs.iter().next().map(|(_, v)| v)
    } else {
        None
    };
    let target_value = outputs
        .get("sentence_embedding")
        .or(fallback_ref.as_deref())
        .ok_or_else(|| SenseError::Backend("ONNX model produced no outputs".to_owned()))?;
    let (shape, data) = target_value
        .try_extract_tensor::<f32>()
        .map_err(|e| SenseError::Backend(format!("failed to extract float tensor: {e}")))?;
    let dims: Vec<usize> = shape
        .iter()
        .map(|&d| usize::try_from(d).unwrap_or(0))
        .collect();

    if dims.len() == 2 && dims[0] == bs && dims[1] > 0 {
        let dim = dims[1];
        let expected_len = bs
            .checked_mul(dim)
            .ok_or_else(|| SenseError::Backend("ONNX embedding tensor size overflow".to_owned()))?;
        if data.len() < expected_len {
            return Err(SenseError::Backend(format!(
                "ONNX embedding tensor too short: expected at least {expected_len} floats, got {}",
                data.len()
            )));
        }
        let mut out = Vec::with_capacity(bs);
        for row in 0..bs {
            let start = row * dim;
            out.push(data[start..start + dim].to_vec());
        }
        Ok(out)
    } else if dims.len() == 3 && dims[0] == bs && dims[1] == seq_len && dims[2] > 0 {
        let dim = dims[2];
        let expected_len = bs
            .checked_mul(seq_len)
            .and_then(|v| v.checked_mul(dim))
            .ok_or_else(|| SenseError::Backend("ONNX embedding tensor size overflow".to_owned()))?;
        if data.len() < expected_len {
            return Err(SenseError::Backend(format!(
                "ONNX embedding tensor too short: expected at least {expected_len} floats, got {}",
                data.len()
            )));
        }
        let mut out = Vec::with_capacity(bs);
        for row in 0..bs {
            let mut pooled = vec![0.0f32; dim];
            let mut count = 0.0f32;
            for tok in 0..seq_len {
                if attention_mask[row * seq_len + tok] == 0 {
                    continue;
                }
                count += 1.0;
                let base = (row * seq_len + tok) * dim;
                for (acc, &val) in pooled.iter_mut().zip(&data[base..base + dim]) {
                    *acc += val;
                }
            }
            if count > 0.0 {
                let inv = 1.0 / count;
                for v in &mut pooled {
                    *v *= inv;
                }
            }
            out.push(pooled);
        }
        Ok(out)
    } else {
        Err(SenseError::Backend(format!(
            "unexpected embedding output shape: {dims:?}"
        )))
    }
}

impl OnnxGemmaBackend {
    /// Creates a lazy `EmbeddingGemma 2` ONNX backend capped to 4 CPU intra-op threads.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            inner: Mutex::new(None),
            intra_threads: DEFAULT_INTRA_THREADS,
        }
    }

    /// Creates a lazy `EmbeddingGemma 2` ONNX backend configured with `intra_threads` CPU
    /// intra-op threads, clamped to `1..=MAX_INTRA_THREADS`.
    #[must_use]
    pub fn with_threads(intra_threads: usize) -> Self {
        Self {
            inner: Mutex::new(None),
            intra_threads: intra_threads.clamp(1, MAX_INTRA_THREADS),
        }
    }

    fn ensure_loaded<'a>(
        &'a self,
        guard: &'a mut Option<LoadedEmbedder>,
    ) -> Result<&'a mut LoadedEmbedder, SenseError> {
        if guard.is_none() {
            *guard = Some(load_embedder(self.intra_threads)?);
        }
        guard
            .as_mut()
            .ok_or_else(|| SenseError::Backend("embedder failed to initialise".to_owned()))
    }
}

impl EmbedBackend for OnnxGemmaBackend {
    fn model_name(&self) -> &str {
        MODEL_NAME
    }

    fn model_version(&self) -> &str {
        MODEL_VERSION
    }

    fn native_dim(&self) -> u16 {
        NATIVE_DIM
    }

    fn embed_documents(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, SenseError> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        // Sort by byte length before padding so short clips do not pay for the longest clip.
        let mut order: Vec<usize> = (0..texts.len()).collect();
        order.sort_by_key(|&i| texts[i].len());
        let sorted_texts: Vec<String> = order.iter().map(|&i| texts[i].clone()).collect();

        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let loaded = self.ensure_loaded(&mut guard)?;
        let mut sorted_vecs = Vec::with_capacity(sorted_texts.len());
        for chunk in sorted_texts.chunks(ONNX_SUB_BATCH) {
            let chunk_vecs = run_encoded_batch(loaded, chunk)?;
            sorted_vecs.extend(chunk_vecs);
        }
        if sorted_vecs.len() != texts.len() {
            return Err(SenseError::Backend(format!(
                "expected {} embeddings, got {}",
                texts.len(),
                sorted_vecs.len()
            )));
        }
        let mut restored = vec![Vec::new(); texts.len()];
        for (orig_idx, vec) in order.into_iter().zip(sorted_vecs) {
            restored[orig_idx] = vec;
        }
        Ok(restored)
    }

    fn embed_query(&self, query: &str) -> Result<Vec<f32>, SenseError> {
        let prefixed = format!("{QUERY_PREFIX}{query}");
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let loaded = self.ensure_loaded(&mut guard)?;
        let mut vecs = run_encoded_batch(loaded, &[prefixed])?;
        vecs.pop()
            .ok_or_else(|| SenseError::Backend("query embedding returned empty output".to_owned()))
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "home(time): measures model download/load warmup latency"
    )]
    fn warm(&self) -> Result<WarmReport, SenseError> {
        let start = Instant::now();
        let _vec = self.embed_query("warmup")?;
        Ok(WarmReport {
            backend: "onnx-gemma2".to_owned(),
            model_name: MODEL_NAME.to_owned(),
            model_version: MODEL_VERSION.to_owned(),
            warmed: true,
            ms: start.elapsed().as_secs_f64() * 1000.0,
        })
    }
}
