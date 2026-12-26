//! Peer-UID-authenticated local Unix domain socket query server (`sense.sock`).
//!
//! Runs on demand with a bounded `--idle-exit` timeout (default 30 s) and unlinks its socket file
//! cleanly on exit so idle embedding memory drops to `0 MiB`.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::Shutdown;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::time::{sleep, timeout};

use crate::SenseError;
use crate::embed::EmbedBackend;

/// Default socket filename inside Shelf's data directory.
pub const SENSE_SOCKET_FILENAME: &str = "sense.sock";
/// Maximum single JSON request line size accepted over `sense.sock`.
const MAX_REQUEST_BYTES: u64 = 16 * 1024;
/// Maximum single JSON response line size accepted by clients.
const MAX_RESPONSE_BYTES: u64 = 256 * 1024;
/// Per-request read/write deadline.
const IO_TIMEOUT: Duration = Duration::from_secs(5);
/// Idle-check poll interval inside the accept loop.
const IDLE_CHECK_INTERVAL: Duration = Duration::from_millis(100);

/// JSON request sent as a single newline-terminated line over `sense.sock`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum SenseRequest {
    Ping,
    EmbedQuery { query: String },
    Shutdown,
}

/// JSON response returned as a single newline-terminated line over `sense.sock`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SenseResponse {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dim: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vec: Option<Vec<f32>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl SenseResponse {
    fn err(msg: impl Into<String>) -> Self {
        Self {
            ok: false,
            model_name: None,
            model_version: None,
            dim: None,
            vec: None,
            error: Some(msg.into()),
        }
    }
}

/// Summary printed when `sense.sock` exits cleanly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServeSummary {
    pub socket_path: String,
    pub requests_served: u64,
    pub reason: String,
}

/// Drop guard that only unlinks the socket file if `(dev, ino)` still matches the one we bound.
struct SocketFileGuard {
    path: PathBuf,
    dev: u64,
    ino: u64,
}

impl Drop for SocketFileGuard {
    fn drop(&mut self) {
        let Ok(meta) = fs::symlink_metadata(&self.path) else {
            return;
        };
        if meta.dev() == self.dev && meta.ino() == self.ino {
            drop(fs::remove_file(&self.path));
        }
    }
}

fn prepare_socket_listener(
    path: &Path,
) -> Result<(std::os::unix::net::UnixListener, SocketFileGuard), SenseError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    if fs::symlink_metadata(path).is_ok() {
        // Refuse to replace a live server listening on the same socket.
        if StdUnixStream::connect(path).is_ok() {
            return Err(SenseError::Backend(format!(
                "another sense.sock server is already listening at {}",
                path.display()
            )));
        }
        drop(fs::remove_file(path));
    }
    let listener = std::os::unix::net::UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    let meta = fs::symlink_metadata(path)?;
    let guard = SocketFileGuard {
        path: path.to_path_buf(),
        dev: meta.dev(),
        ino: meta.ino(),
    };
    Ok((listener, guard))
}

async fn read_json_line(stream: &mut UnixStream) -> Result<Option<SenseRequest>, String> {
    let mut buf = Vec::new();
    let reader = tokio::io::BufReader::new(stream);
    let mut limited = reader.take(MAX_REQUEST_BYTES + 1);
    let read = limited
        .read_until(b'\n', &mut buf)
        .await
        .map_err(|e| format!("read error: {e}"))?;
    if read == 0 {
        return Ok(None);
    }
    if buf.len() as u64 > MAX_REQUEST_BYTES {
        return Err("request exceeded 16 KiB limit".to_owned());
    }
    while buf.last().is_some_and(|&b| b == b'\n' || b == b'\r') {
        buf.pop();
    }
    if buf.is_empty() {
        return Ok(None);
    }
    serde_json::from_slice::<SenseRequest>(&buf)
        .map(Some)
        .map_err(|e| format!("invalid request JSON: {e}"))
}

async fn write_response(stream: &mut UnixStream, resp: &SenseResponse) {
    let Ok(mut line) = serde_json::to_vec(resp) else {
        return;
    };
    line.push(b'\n');
    drop(timeout(IO_TIMEOUT, stream.write_all(&line)).await);
    drop(stream.shutdown().await);
}

/// Binds `socket_path` (`0600`), authenticates peers by effective UID, serves `ping` /
/// `embed_query` / `shutdown`, and exits cleanly after `idle_exit` of inactivity.
#[expect(
    clippy::disallowed_methods,
    reason = "home(time): enforces bounded idle-exit timeout so helper memory returns to 0 MiB"
)]
pub fn serve_socket(
    socket_path: &Path,
    backend: Arc<dyn EmbedBackend + Send + Sync>,
    idle_exit: Duration,
) -> Result<ServeSummary, SenseError> {
    let (std_listener, _guard) = prepare_socket_listener(socket_path)?;
    let my_uid = rustix::process::geteuid().as_raw();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(2)
        .enable_io()
        .enable_time()
        .build()?;

    let (requests_served, reason) = runtime.block_on(async move {
        let listener = match UnixListener::from_std(std_listener) {
            Ok(l) => l,
            Err(err) => return (0u64, format!("listener error: {err}")),
        };
        let mut last_activity = Instant::now();
        let mut served = 0u64;

        loop {
            let elapsed = last_activity.elapsed();
            if elapsed >= idle_exit {
                return (served, "idle_exit".to_owned());
            }
            let wait = (idle_exit - elapsed).min(IDLE_CHECK_INTERVAL);
            let accepted = match timeout(wait, listener.accept()).await {
                Ok(Ok((stream, _))) => stream,
                Ok(Err(_)) => {
                    sleep(Duration::from_millis(25)).await;
                    continue;
                }
                Err(_) => continue,
            };

            let same_uid = accepted.peer_cred().is_ok_and(|cred| cred.uid() == my_uid);
            if !same_uid {
                continue;
            }

            let mut stream = accepted;
            let req = match timeout(IO_TIMEOUT, read_json_line(&mut stream)).await {
                Ok(Ok(Some(req))) => req,
                Ok(Ok(None)) => continue,
                Ok(Err(msg)) => {
                    write_response(&mut stream, &SenseResponse::err(msg)).await;
                    continue;
                }
                Err(_) => continue,
            };

            last_activity = Instant::now();
            served += 1;

            match req {
                SenseRequest::Ping => {
                    let resp = SenseResponse {
                        ok: true,
                        model_name: Some(backend.model_name().to_owned()),
                        model_version: Some(backend.model_version().to_owned()),
                        dim: Some(backend.native_dim()),
                        vec: None,
                        error: None,
                    };
                    write_response(&mut stream, &resp).await;
                }
                SenseRequest::EmbedQuery { query } => {
                    let backend_clone = Arc::clone(&backend);
                    let res =
                        tokio::task::spawn_blocking(move || backend_clone.embed_query(&query))
                            .await;
                    last_activity = Instant::now();
                    let resp = match res {
                        Ok(Ok(vec)) => SenseResponse {
                            ok: true,
                            model_name: Some(backend.model_name().to_owned()),
                            model_version: Some(backend.model_version().to_owned()),
                            dim: Some(
                                u16::try_from(vec.len()).unwrap_or_else(|_| backend.native_dim()),
                            ),
                            vec: Some(vec),
                            error: None,
                        },
                        Ok(Err(err)) => SenseResponse::err(err.to_string()),
                        Err(err) => SenseResponse::err(format!("embed worker failed: {err}")),
                    };
                    write_response(&mut stream, &resp).await;
                }
                SenseRequest::Shutdown => {
                    let resp = SenseResponse {
                        ok: true,
                        model_name: None,
                        model_version: None,
                        dim: None,
                        vec: None,
                        error: None,
                    };
                    write_response(&mut stream, &resp).await;
                    return (served, "shutdown".to_owned());
                }
            }
        }
    });

    Ok(ServeSummary {
        socket_path: socket_path.display().to_string(),
        requests_served,
        reason,
    })
}

fn send_request(
    socket_path: &Path,
    req: &SenseRequest,
    req_timeout: Duration,
) -> Result<SenseResponse, SenseError> {
    let mut stream = StdUnixStream::connect(socket_path)?;
    stream.set_read_timeout(Some(req_timeout))?;
    stream.set_write_timeout(Some(req_timeout))?;
    let mut payload = serde_json::to_vec(req)?;
    payload.push(b'\n');
    stream.write_all(&payload)?;
    stream.flush()?;
    stream.shutdown(Shutdown::Write)?;

    let mut line = Vec::new();
    let reader = BufReader::new(stream);
    let mut limited = std::io::Read::take(reader, MAX_RESPONSE_BYTES + 1);
    limited.read_until(b'\n', &mut line)?;
    if line.len() as u64 > MAX_RESPONSE_BYTES {
        return Err(SenseError::Backend(
            "sense.sock response exceeded 256 KiB limit".to_owned(),
        ));
    }
    if line.is_empty() {
        return Err(SenseError::Backend(
            "sense.sock closed connection without replying".to_owned(),
        ));
    }
    Ok(serde_json::from_slice(&line)?)
}

/// Sends a `ping` request to `sense.sock`.
pub fn ping_sense_socket(
    socket_path: &Path,
    req_timeout: Duration,
) -> Result<SenseResponse, SenseError> {
    send_request(socket_path, &SenseRequest::Ping, req_timeout)
}

/// Sends an `embed_query` request to `sense.sock` and returns the raw float vector.
pub fn query_sense_socket(
    socket_path: &Path,
    query: &str,
    req_timeout: Duration,
) -> Result<Vec<f32>, SenseError> {
    let resp = send_request(
        socket_path,
        &SenseRequest::EmbedQuery {
            query: query.to_owned(),
        },
        req_timeout,
    )?;
    if !resp.ok {
        return Err(SenseError::Backend(
            resp.error
                .unwrap_or_else(|| "sense.sock returned error".to_owned()),
        ));
    }
    resp.vec
        .ok_or_else(|| SenseError::Backend("sense.sock response missing vec field".to_owned()))
}

/// Sends a `shutdown` request to `sense.sock`.
pub fn shutdown_sense_socket(socket_path: &Path, req_timeout: Duration) -> Result<(), SenseError> {
    let resp = send_request(socket_path, &SenseRequest::Shutdown, req_timeout)?;
    if !resp.ok {
        return Err(SenseError::Backend(
            resp.error.unwrap_or_else(|| "shutdown refused".to_owned()),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WarmReport;
    use std::thread;

    struct MockServeBackend;

    impl EmbedBackend for MockServeBackend {
        fn model_name(&self) -> &str {
            "mock-serve"
        }

        fn model_version(&self) -> &str {
            "v1"
        }

        fn native_dim(&self) -> u16 {
            4
        }

        fn embed_documents(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, SenseError> {
            Ok(texts.iter().map(|_| vec![1.0, 0.0, 0.0, 0.0]).collect())
        }

        fn embed_query(&self, query: &str) -> Result<Vec<f32>, SenseError> {
            let len = query.len() as f32;
            Ok(vec![len, 0.5, 0.25, 0.0])
        }

        fn warm(&self) -> Result<WarmReport, SenseError> {
            Ok(WarmReport {
                backend: "mock".to_owned(),
                model_name: "mock-serve".to_owned(),
                model_version: "v1".to_owned(),
                warmed: true,
                ms: 0.1,
            })
        }
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "integration test owns and joins the spawned serve_socket thread"
    )]
    fn serve_handles_ping_embed_query_and_idle_exits_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join(SENSE_SOCKET_FILENAME);
        let sock_srv = sock.clone();
        let backend: Arc<dyn EmbedBackend + Send + Sync> = Arc::new(MockServeBackend);

        let handle =
            thread::spawn(move || serve_socket(&sock_srv, backend, Duration::from_millis(400)));

        // Wait briefly for socket bind.
        let start = Instant::now();
        while !sock.exists() && start.elapsed() < Duration::from_secs(2) {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(sock.exists(), "sense.sock was not created");

        let mode = fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let ping = ping_sense_socket(&sock, Duration::from_secs(2)).unwrap();
        assert!(ping.ok);
        assert_eq!(ping.model_name.as_deref(), Some("mock-serve"));
        assert_eq!(ping.dim, Some(4));

        let vec = query_sense_socket(&sock, "hello", Duration::from_secs(2)).unwrap();
        assert_eq!(vec, vec![5.0, 0.5, 0.25, 0.0]);

        let summary = handle.join().unwrap().unwrap();
        assert_eq!(summary.reason, "idle_exit");
        assert_eq!(summary.requests_served, 2);
        assert!(!sock.exists(), "sense.sock should be unlinked on exit");
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "integration test owns and joins the spawned serve_socket thread"
    )]
    fn serve_shuts_down_immediately_on_shutdown_op() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join(SENSE_SOCKET_FILENAME);
        let sock_srv = sock.clone();
        let backend: Arc<dyn EmbedBackend + Send + Sync> = Arc::new(MockServeBackend);

        let handle =
            thread::spawn(move || serve_socket(&sock_srv, backend, Duration::from_secs(30)));
        let start = Instant::now();
        while !sock.exists() && start.elapsed() < Duration::from_secs(2) {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(sock.exists());

        shutdown_sense_socket(&sock, Duration::from_secs(2)).unwrap();
        let summary = handle.join().unwrap().unwrap();
        assert_eq!(summary.reason, "shutdown");
        assert!(!sock.exists());
    }
}
