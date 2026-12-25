//! macOS Apple Vision OCR backend wrapping the standalone `shelf-vision-ocr` Swift helper.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::{OcrBackend, OcrFileResult, SenseError, WarmReport};

/// Model name stored in `item_ocr.model_name`.
pub const MODEL_NAME: &str = "apple-vision-accurate";
/// Model version stored in `item_ocr.model_version`.
pub const MODEL_VERSION: &str = "v1";
/// Default image count per helper invocation.
pub const DEFAULT_BATCH_SIZE: usize = 16;
/// Hard deadline for `--warm` (first-run CoreML compilation took ~45 s in Stage A).
pub const WARM_TIMEOUT: Duration = Duration::from_secs(120);
/// Hard deadline for a normal batch invocation.
pub const BATCH_TIMEOUT: Duration = Duration::from_secs(60);
/// Maximum bytes read from helper stdout (guards against runaway subprocess output).
const MAX_HELPER_STDOUT_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum bytes read from helper stderr.
const MAX_HELPER_STDERR_BYTES: u64 = 1024 * 1024;
/// Poll interval while waiting for the bounded helper process to exit.
const POLL_INTERVAL: Duration = Duration::from_millis(20);

#[derive(Debug, Deserialize)]
struct WarmOutput {
    warmed: bool,
    ms: f64,
}

/// Out-of-process Apple Vision OCR backend.
#[derive(Debug, Clone)]
pub struct MacosVisionBackend {
    helper_path: PathBuf,
    batch_timeout: Duration,
    warm_timeout: Duration,
}

impl MacosVisionBackend {
    /// Creates a backend pointing at an explicit `shelf-vision-ocr` executable path.
    #[must_use]
    pub fn with_helper(helper_path: PathBuf) -> Self {
        Self {
            helper_path,
            batch_timeout: BATCH_TIMEOUT,
            warm_timeout: WARM_TIMEOUT,
        }
    }

    /// Resolves `shelf-vision-ocr` via `SHELF_VISION_OCR_BIN`, sibling of `current_exe()`, or
    /// `/Applications/Shelf.app/Contents/MacOS/shelf-vision-ocr`.
    pub fn locate() -> Result<Self, SenseError> {
        if let Ok(override_path) = std::env::var("SHELF_VISION_OCR_BIN")
            && !override_path.trim().is_empty()
        {
            let path = PathBuf::from(override_path.trim());
            if path.is_file() {
                return Ok(Self::with_helper(path));
            }
            return Err(SenseError::Unavailable(format!(
                "SHELF_VISION_OCR_BIN does not exist: {}",
                path.display()
            )));
        }

        if let Ok(exe) = std::env::current_exe()
            && let Some(dir) = exe.parent()
        {
            let sibling = dir.join("shelf-vision-ocr");
            if sibling.is_file() {
                return Ok(Self::with_helper(sibling));
            }
        }

        let app_helper = PathBuf::from("/Applications/Shelf.app/Contents/MacOS/shelf-vision-ocr");
        if app_helper.is_file() {
            return Ok(Self::with_helper(app_helper));
        }

        Err(SenseError::Unavailable(
            "shelf-vision-ocr helper not found (set SHELF_VISION_OCR_BIN or install Shelf.app)"
                .to_owned(),
        ))
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "home(process): bounded OCR helper execution with kill-on-timeout"
    )]
    fn run_helper(
        &self,
        args: &[&str],
        stdin_payload: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<String, SenseError> {
        let mut child = Command::new(&self.helper_path)
            .args(args)
            .stdin(if stdin_payload.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;

        let writer = if let Some(payload) = stdin_payload
            && let Some(mut stdin) = child.stdin.take()
        {
            let bytes = payload.to_vec();
            // Spawn an owned writer thread so large batches cannot deadlock full pipes.
            Some(thread::spawn(move || {
                drop(stdin.write_all(&bytes));
                drop(stdin.flush());
            }))
        } else {
            None
        };

        let mut stdout = child.stdout.take();
        let mut stderr = child.stderr.take();
        let out_reader = thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(ref mut r) = stdout {
                drop(
                    r.take(MAX_HELPER_STDOUT_BYTES.saturating_add(1))
                        .read_to_end(&mut buf),
                );
            }
            buf
        });
        let err_reader = thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(ref mut r) = stderr {
                drop(r.take(MAX_HELPER_STDERR_BYTES).read_to_end(&mut buf));
            }
            buf
        });

        let status_res = wait_with_timeout(&mut child, timeout);
        // Always join every pipe thread after kill/wait so timeouts never leak detached threads.
        if let Some(writer) = writer {
            drop(writer.join());
        }
        let stdout_bytes = out_reader.join().unwrap_or_default();
        let stderr_bytes = err_reader.join().unwrap_or_default();
        let status = status_res?;
        if stdout_bytes.len() as u64 > MAX_HELPER_STDOUT_BYTES {
            return Err(SenseError::Backend(format!(
                "shelf-vision-ocr stdout exceeded {MAX_HELPER_STDOUT_BYTES} byte limit"
            )));
        }
        finish_output(status, &stdout_bytes, &stderr_bytes)
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(time): bounded deadline polling with kill-on-timeout for OCR subprocess"
)]
fn wait_with_timeout(
    child: &mut std::process::Child,
    timeout: Duration,
) -> Result<std::process::ExitStatus, SenseError> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            drop(child.kill());
            drop(child.wait());
            return Err(SenseError::Timeout(timeout));
        }
        thread::sleep(POLL_INTERVAL);
    }
}

fn finish_output(
    status: std::process::ExitStatus,
    stdout_bytes: &[u8],
    stderr_bytes: &[u8],
) -> Result<String, SenseError> {
    if !status.success() {
        let stderr = String::from_utf8_lossy(stderr_bytes);
        let detail = stderr.trim();
        return Err(SenseError::Backend(if detail.is_empty() {
            format!("shelf-vision-ocr exited with {status}")
        } else {
            format!("shelf-vision-ocr exited with {status}: {detail}")
        }));
    }
    Ok(String::from_utf8_lossy(stdout_bytes).into_owned())
}

impl OcrBackend for MacosVisionBackend {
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
        let mut results = Vec::with_capacity(paths.len());
        for chunk in paths.chunks(DEFAULT_BATCH_SIZE) {
            let mut stdin_buf = String::new();
            for p in chunk {
                stdin_buf.push_str(&p.to_string_lossy());
                stdin_buf.push('\n');
            }
            let stdout = self.run_helper(&[], Some(stdin_buf.as_bytes()), self.batch_timeout)?;
            let mut chunk_results = Vec::with_capacity(chunk.len());
            for line in stdout.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let parsed: OcrFileResult = serde_json::from_str(trimmed)?;
                chunk_results.push(parsed);
            }
            if chunk_results.len() != chunk.len() {
                return Err(SenseError::Backend(format!(
                    "expected {} OCR results, got {}",
                    chunk.len(),
                    chunk_results.len()
                )));
            }
            results.extend(chunk_results);
        }
        Ok(results)
    }

    fn warm(&self) -> Result<WarmReport, SenseError> {
        let stdout = self.run_helper(&["--warm"], None, self.warm_timeout)?;
        let line = stdout
            .lines()
            .find(|l| !l.trim().is_empty())
            .ok_or_else(|| SenseError::Backend("empty output from --warm".to_owned()))?;
        let parsed: WarmOutput = serde_json::from_str(line.trim())?;
        Ok(WarmReport {
            backend: "macos-vision".to_owned(),
            model_name: MODEL_NAME.to_owned(),
            model_version: MODEL_VERSION.to_owned(),
            warmed: parsed.warmed,
            ms: parsed.ms,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ndjson_batch_lines() {
        let sample =
            r#"{"path":"/tmp/a.png","text":"hello world","word_count":2,"ms":12.5,"error":null}"#;
        let parsed: OcrFileResult = serde_json::from_str(sample).unwrap();
        assert_eq!(parsed.path, "/tmp/a.png");
        assert_eq!(parsed.text, "hello world");
        assert_eq!(parsed.word_count, 2);
        assert!(parsed.error.is_none());
    }

    #[cfg(unix)]
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test writes executable fake helper script and measures kill latency"
    )]
    fn timeout_kills_child_and_joins_threads_promptly() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("hang-helper.sh");
        std::fs::write(&script, "#!/bin/sh\nexec sleep 10\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut backend = MacosVisionBackend::with_helper(script);
        backend.batch_timeout = Duration::from_millis(200);

        let started = Instant::now();
        let err = backend
            .ocr_batch(&[PathBuf::from("dummy.png")])
            .unwrap_err();
        let elapsed = started.elapsed();

        assert!(
            matches!(err, SenseError::Timeout(_)),
            "expected Timeout error, got {err:?}"
        );
        assert!(
            elapsed < Duration::from_secs(3),
            "timed out helper took too long to kill and join: {elapsed:?}"
        );
    }
}
