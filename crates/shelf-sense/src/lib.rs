//! Out-of-process on-demand OCR and semantic embedding helper for Shelf.
//!
//! Runs completely outside `shelf-desktop` and `shelf-cli` so CoreML, Vision, and ONNX Runtime
//! memory returns to `0 MiB` on process exit and never touches live clipboard capture.

pub mod embed;
#[cfg(feature = "embed-onnx")]
pub mod embed_onnx;
#[cfg(feature = "oar-ocr")]
pub mod linux_oar;
pub mod macos_vision;
pub mod serve;
pub mod zstd_sniff;

use std::io::{ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Timeout for notifying a live `Shelf.app` listener on `shelf.sock`.
const NOTIFY_TIMEOUT: Duration = Duration::from_millis(500);
/// Listener acknowledgement byte (`shelf-cli/src/ipc.rs`).
const NOTIFY_TAKEN: u8 = b'+';

/// Errors returned by OCR/embedding backends and the `shelf-sense` runner.
#[derive(Debug, Error)]
pub enum SenseError {
    /// Local SQLite/blob store failure.
    #[error("store error: {0}")]
    Store(#[from] shelf_store::StoreError),
    /// Filesystem or subprocess I/O failure.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// JSON parsing or serialization failure.
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    /// Zstd decompression or payload cap failure.
    #[error("decompression error: {0}")]
    Decompress(String),
    /// Backend binary or model missing or unconfigured.
    #[error("backend unavailable: {0}")]
    Unavailable(String),
    /// Backend exceeded its hard deadline and was killed.
    #[error("backend timed out after {0:?}")]
    Timeout(Duration),
    /// Backend exited non-zero or returned malformed output.
    #[error("backend failed: {0}")]
    Backend(String),
}

/// OCR result for one image file in a batch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OcrFileResult {
    pub path: String,
    pub text: String,
    pub word_count: usize,
    pub ms: f64,
    #[serde(default)]
    pub error: Option<String>,
}

/// Outcome of warming an OCR or embedding backend (compiling graphs or loading ONNX models).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WarmReport {
    pub backend: String,
    pub model_name: String,
    pub model_version: String,
    pub warmed: bool,
    pub ms: f64,
}

/// Pluggable OCR backend abstraction.
pub trait OcrBackend {
    /// Stable model identifier persisted in `item_ocr.model_name`.
    fn model_name(&self) -> &str;
    /// Stable model revision persisted in `item_ocr.model_version`.
    fn model_version(&self) -> &str;
    /// Runs OCR across a batch of local image files, returning one result per input path.
    fn ocr_batch(&self, paths: &[PathBuf]) -> Result<Vec<OcrFileResult>, SenseError>;
    /// Warms up the backend so subsequent invocations avoid first-run compilation stalls.
    fn warm(&self) -> Result<WarmReport, SenseError>;
}

/// Best-effort notification sent to `<data_dir>/shelf.sock` so a live `Shelf.app` refreshes its
/// `MemIndex` and `VectorIndex` after OCR or vector updates are committed, without re-spawning
/// `shelf-sense`. Returns `true` if acknowledged.
#[must_use]
pub fn notify_shelf_sock(data_dir: &Path) -> bool {
    let sock_path = data_dir.join("shelf.sock");
    if !sock_path.exists() {
        return false;
    }
    let Ok(mut stream) = UnixStream::connect(&sock_path) else {
        return false;
    };
    if stream.set_write_timeout(Some(NOTIFY_TIMEOUT)).is_err()
        || stream.set_read_timeout(Some(NOTIFY_TIMEOUT)).is_err()
    {
        return false;
    }
    let payload = br#"{"event":"sense_updated"}"#;
    let mut line = Vec::with_capacity(payload.len() + 1);
    line.extend_from_slice(payload);
    line.push(b'\n');
    let mut ack = [0u8; 1];
    match stream.write_all(&line) {
        Ok(()) => {}
        Err(err)
            if matches!(
                err.kind(),
                ErrorKind::NotFound | ErrorKind::ConnectionRefused | ErrorKind::BrokenPipe
            ) =>
        {
            return false;
        }
        Err(_) => return false,
    }
    stream.shutdown(Shutdown::Write).is_ok()
        && stream.read_exact(&mut ack).is_ok()
        && ack == [NOTIFY_TAKEN]
}

/// Writes an uncompressed minimal 64x32 white 24-bit BMP for backend warmup tests.
#[must_use]
pub fn synthetic_warm_bmp(width: u32, height: u32) -> Vec<u8> {
    let row_stride = (width * 3).div_ceil(4) * 4;
    let pixel_bytes = row_stride * height;
    let file_size = 54 + pixel_bytes;
    let mut buf = Vec::with_capacity(file_size as usize);
    buf.extend_from_slice(b"BM");
    buf.extend_from_slice(&file_size.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&54u32.to_le_bytes());
    buf.extend_from_slice(&40u32.to_le_bytes());
    buf.extend_from_slice(&width.to_le_bytes());
    buf.extend_from_slice(&height.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&24u16.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.extend_from_slice(&pixel_bytes.to_le_bytes());
    buf.extend_from_slice(&2835u32.to_le_bytes());
    buf.extend_from_slice(&2835u32.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.resize(file_size as usize, 0xFF);
    buf
}
