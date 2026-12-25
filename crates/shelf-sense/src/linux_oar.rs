//! Linux PP-OCRv5 English mobile backend via `oar-ocr` (gated behind `--features oar-ocr`).
//!
//! Uses the Stage A winning 12.1 MiB English bundle (`pp-ocrv5_mobile_det.onnx`,
//! `en_pp-ocrv5_mobile_rec.onnx`, `ppocrv5_en_dict.txt`) on CPU with 4 intra-op threads so
//! background indexing stays polite while keeping ~230 MiB peak RSS and returning to 0 MiB on exit.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use oar_ocr::core::config::{OrtExecutionProvider, OrtSessionConfig};
use oar_ocr::prelude::*;

use crate::{OcrBackend, OcrFileResult, SenseError, WarmReport, synthetic_warm_bmp};

/// Model name stored in `item_ocr.model_name`.
pub const MODEL_NAME: &str = "pp-ocrv5-en-mobile";
/// Model version stored in `item_ocr.model_version`.
pub const MODEL_VERSION: &str = "v1";

const DET_FILE: &str = "pp-ocrv5_mobile_det.onnx";
const REC_FILE: &str = "en_pp-ocrv5_mobile_rec.onnx";
const DICT_FILE: &str = "ppocrv5_en_dict.txt";
const DEFAULT_INTRA_THREADS: usize = 4;

fn resolve_model_paths() -> Result<(String, String, String), SenseError> {
    if let Ok(dir) = std::env::var("SHELF_SENSE_MODEL_DIR")
        && !dir.trim().is_empty()
    {
        let base = Path::new(dir.trim());
        let det = base.join(DET_FILE);
        let rec = base.join(REC_FILE);
        let dict = base.join(DICT_FILE);
        let missing: Vec<&str> = [(DET_FILE, &det), (REC_FILE, &rec), (DICT_FILE, &dict)]
            .into_iter()
            .filter_map(|(name, path)| (!path.is_file()).then_some(name))
            .collect();
        if !missing.is_empty() {
            return Err(SenseError::Unavailable(format!(
                "SHELF_SENSE_MODEL_DIR ({}) is missing required model file(s): {}",
                base.display(),
                missing.join(", ")
            )));
        }
        return Ok((
            det.to_string_lossy().into_owned(),
            rec.to_string_lossy().into_owned(),
            dict.to_string_lossy().into_owned(),
        ));
    }
    Ok((
        DET_FILE.to_owned(),
        REC_FILE.to_owned(),
        DICT_FILE.to_owned(),
    ))
}

/// Lazy CPU PP-OCRv5 backend backed by `oar-ocr`.
pub struct LinuxOarBackend {
    engine: Mutex<Option<OAROCR>>,
    intra_threads: usize,
}

impl std::fmt::Debug for LinuxOarBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let loaded = self
            .engine
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some();
        f.debug_struct("LinuxOarBackend")
            .field("loaded", &loaded)
            .field("intra_threads", &self.intra_threads)
            .finish()
    }
}

impl Default for LinuxOarBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl LinuxOarBackend {
    /// Creates a lazy PP-OCRv5 backend with the Stage A recommended CPU thread cap.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            engine: Mutex::new(None),
            intra_threads: DEFAULT_INTRA_THREADS,
        }
    }

    fn ensure_loaded<'a>(
        &'a self,
        guard: &'a mut Option<OAROCR>,
    ) -> Result<&'a OAROCR, SenseError> {
        if guard.is_none() {
            let (det, rec, dict) = resolve_model_paths()?;
            let ort_cfg = OrtSessionConfig::new()
                .with_execution_providers(vec![OrtExecutionProvider::CPU])
                .with_intra_threads(self.intra_threads);
            let ocr = OAROCRBuilder::new(det.as_str(), rec.as_str(), dict.as_str())
                .ort_session(ort_cfg)
                .build()
                .map_err(|e| SenseError::Backend(e.to_string()))?;
            *guard = Some(ocr);
        }
        guard
            .as_ref()
            .ok_or_else(|| SenseError::Backend("OCR engine failed to initialise".to_owned()))
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(time): measures per-image OCR latency for diagnostics"
)]
fn run_one(ocr: &OAROCR, path: &Path) -> OcrFileResult {
    let start = Instant::now();
    let path_str = path.to_string_lossy().into_owned();
    let img = match load_image(path) {
        Ok(im) => im,
        Err(err) => {
            return OcrFileResult {
                path: path_str,
                text: String::new(),
                word_count: 0,
                ms: start.elapsed().as_secs_f64() * 1000.0,
                error: Some(err.to_string()),
            };
        }
    };
    match ocr.predict_with_rows(&[img]) {
        Ok(mut pages) => {
            let Some(page_with_rows) = pages.pop() else {
                return OcrFileResult {
                    path: path_str,
                    text: String::new(),
                    word_count: 0,
                    ms: start.elapsed().as_secs_f64() * 1000.0,
                    error: Some("empty OCR output slice".to_owned()),
                };
            };
            let page = page_with_rows.page;
            let joined = page
                .text_by_rows(&page_with_rows.row_ids)
                .unwrap_or_else(|_| page.concatenated_text("\n"));
            let trimmed = joined.trim().to_owned();
            let word_count = trimmed.split_whitespace().count();
            OcrFileResult {
                path: path_str,
                text: trimmed,
                word_count,
                ms: start.elapsed().as_secs_f64() * 1000.0,
                error: None,
            }
        }
        Err(err) => OcrFileResult {
            path: path_str,
            text: String::new(),
            word_count: 0,
            ms: start.elapsed().as_secs_f64() * 1000.0,
            error: Some(err.to_string()),
        },
    }
}

impl OcrBackend for LinuxOarBackend {
    fn model_name(&self) -> &str {
        MODEL_NAME
    }

    fn model_version(&self) -> &str {
        MODEL_VERSION
    }

    fn ocr_batch(&self, paths: &[PathBuf]) -> Result<Vec<OcrFileResult>, SenseError> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let mut guard = self.engine.lock().unwrap_or_else(PoisonError::into_inner);
        let ocr = self.ensure_loaded(&mut guard)?;
        let mut results = Vec::with_capacity(paths.len());
        for path in paths {
            results.push(run_one(ocr, path));
        }
        Ok(results)
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "home(time): measures cold model download/load warmup duration"
    )]
    fn warm(&self) -> Result<WarmReport, SenseError> {
        let start = Instant::now();
        let tmp = tempfile::Builder::new()
            .prefix("shelf-sense-warm-")
            .suffix(".bmp")
            .tempfile()?;
        std::io::Write::write_all(&mut tmp.as_file(), &synthetic_warm_bmp(64, 32))?;
        let mut guard = self.engine.lock().unwrap_or_else(PoisonError::into_inner);
        let ocr = self.ensure_loaded(&mut guard)?;
        let res = run_one(ocr, tmp.path());
        if let Some(err) = res.error {
            return Err(SenseError::Backend(err));
        }
        Ok(WarmReport {
            backend: "linux-oar".to_owned(),
            model_name: MODEL_NAME.to_owned(),
            model_version: MODEL_VERSION.to_owned(),
            warmed: true,
            ms: start.elapsed().as_secs_f64() * 1000.0,
        })
    }
}
