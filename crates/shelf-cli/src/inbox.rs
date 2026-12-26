//! F7 Stage 1 phone-without-an-app HTTP inbox (`shelf inbox`) and per-device token management.
//!
//! Binds strictly to loopback by default (`127.0.0.1:47832`) for use behind `tailscale serve`
//! HTTPS on the always-on Linux box (or `adb reverse` for local Android testing). Phone tokens
//! can add clips (`POST /clip`), read Now (`GET /now`), and search/view non-local-only clips
//! (`GET /search`, `GET /item/:id`, `/thumb`, `/raw`). They can never delete clips, alter
//! settings, or write the host's live clipboard.

use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use http::header::{
    ACCEPT, ALLOW, AUTHORIZATION, CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_SECURITY_POLICY,
    CONTENT_TYPE, HeaderName, HeaderValue, REFERRER_POLICY, WWW_AUTHENTICATE,
    X_CONTENT_TYPE_OPTIONS, X_FRAME_OPTIONS,
};
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use shelf_core::{AgentPolicy, Clock, Page, PrivacyPolicy, SystemClock, WireErrorCode};
use shelf_protocol::formats::{SOURCE_URL_UTI, mime_to_uti};
use shelf_protocol::{
    ActorAttestation, ActorKind, ActorMeta, ClipEvent, ClipEventKind, ClipItem, ContentKind,
    DeviceId, ItemDetails, ItemId, ItemPresence,
};
use shelf_store::{
    InboxTokenRecord, InboxTokenScope, IngestMeta, IngestOptions, IngestOutcome, IngestSourceApp,
    RawRepresentation, RevokeInboxOutcome, SearchCursor, ShelfStore, StoreConfig,
    ingest::decode_text, ingest_clipboard_items_with_provenance, validate_token_name,
};
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, watch};
use tokio::time::timeout;
use url::Url;

use crate::content::{FILE_URL, PLAIN_TEXT, is_plain_text, plain_text_of};
use crate::ipc::{ShelfNotifyEvent, notify_listener};
use crate::ops::{CmdError, SHORT_ID_DIGITS};

/// Default loopback bind address (`shelf-sync` uses `47831`; inbox uses `47832`).
pub const DEFAULT_INBOX_PORT: u16 = 47832;
/// Hard cap on concurrent HTTP connections accepted by `shelf inbox serve`.
const MAX_CONCURRENT_CONNS: usize = 32;
/// Hard cap on simultaneous `POST /clip` uploads being buffered in RAM.
const MAX_CONCURRENT_UPLOADS: usize = 4;
/// Maximum time allowed to receive HTTP request headers on a connection.
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum time allowed to stream a request body.
const BODY_READ_TIMEOUT: Duration = Duration::from_secs(30);
/// Hard lifetime ceiling for one HTTP connection so stalled TCP readers release permits.
const CONNECTION_MAX_LIFETIME: Duration = Duration::from_secs(120);
/// Maximum HTTP header block size (`16 KiB`).
const MAX_HEADER_BYTES: usize = 16 * 1024;
/// Maximum per-connection HTTP read buffer size (`32 KiB`).
const MAX_CONN_BUF_BYTES: usize = 32 * 1024;
/// Maximum raw UTF-8 text payload accepted by `POST /clip` (`text/plain`).
const MAX_TEXT_BODY_BYTES: usize = 1024 * 1024;
/// Maximum raw binary/image payload accepted by `POST /clip` (`16 MiB`).
const MAX_MEDIA_BODY_BYTES: usize = 16 * 1024 * 1024;
/// Maximum JSON request body size (large enough for a 16 MiB base64 payload + fields).
const MAX_JSON_BODY_BYTES: usize = 24 * 1024 * 1024;
/// Maximum inline UTF-8 text bytes returned in `GET /now`.
const NOW_INLINE_TEXT_BYTES: usize = 64 * 1024;
/// Maximum inline UTF-8 text bytes returned in `GET /item/:id` and `GET /now?format=text`.
const ITEM_INLINE_TEXT_BYTES: usize = 1024 * 1024;
/// Minimum interval between updating `last_used_at_ms` on an inbox token (`60 s`).
const TOUCH_INTERVAL_MS: u64 = 60_000;
/// Lean SQLite page cache for the long-lived inbox server (matches `SyncNode`).
const INBOX_SQLITE_CACHE_KIB: u32 = 512;
/// Maximum entries kept in the in-memory per-token idempotency cache.
const MAX_IDEMPOTENCY_CACHE: usize = 256;
/// Maximum search results returned per page.
const MAX_SEARCH_LIMIT: usize = 50;
/// Default search results returned per page.
const DEFAULT_SEARCH_LIMIT: usize = 25;
/// Maximum accepted title length on `POST /clip`.
const MAX_TITLE_CHARS: usize = 200;
/// Maximum accepted source URL length on `POST /clip`.
const MAX_URL_BYTES: usize = 2048;

const UI_HTML: &str = include_str!("inbox_ui.html");
const UI_CSS: &str = include_str!("inbox_ui.css");
const UI_JS: &str = include_str!("inbox_ui.js");
const UI_MANIFEST: &str = include_str!("inbox_manifest.json");
const UI_ICON_SVG: &str = include_str!("inbox_icon.svg");

const STRICT_HTML_CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' blob:; connect-src 'self'; manifest-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'";

/// Runs standalone `shelf inbox serve` without opening an extra unused SQLite handle in `main`.
pub fn run_standalone_inbox_command(
    data_dir: &Path,
    device_id: &DeviceId,
    args: &[String],
) -> Result<Value, CmdError> {
    let Some("serve") = args.first().map(String::as_str) else {
        return Err(usage_error());
    };
    run_serve(data_dir, device_id, &args[1..])
}

/// Runs token-management `shelf inbox token <create|list|revoke>` commands against an opened store.
pub fn run_inbox_command(store: &mut ShelfStore, args: &[String]) -> Result<Value, CmdError> {
    let Some(subcmd) = args.first().map(String::as_str) else {
        return Err(usage_error());
    };
    let rest = &args[1..];
    match subcmd {
        "token" => run_token_command(store, rest),
        other => Err(CmdError::new(
            WireErrorCode::InvalidArgument,
            format!("unknown inbox subcommand {other:?}; expected `serve` or `token`"),
        )),
    }
}

fn usage_error() -> CmdError {
    CmdError::new(
        WireErrorCode::InvalidArgument,
        "usage: shelf inbox <serve [--bind ADDR] [--allow-insecure-http] [--duration-secs N] | token <create|list|revoke>>",
    )
}

fn run_token_command(store: &mut ShelfStore, args: &[String]) -> Result<Value, CmdError> {
    let Some(action) = args.first().map(String::as_str) else {
        return Err(CmdError::new(
            WireErrorCode::InvalidArgument,
            "usage: shelf inbox token <create --name NAME [--scope read-write|read-only|write-only] [--url URL] | list [--all] | revoke ID_OR_NAME>",
        ));
    };
    let rest = &args[1..];
    match action {
        "create" => {
            let mut name: Option<String> = None;
            let mut scope = InboxTokenScope::ReadWrite;
            let mut public_url: Option<String> = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--json" => {}
                    "--name" => {
                        i += 1;
                        let val = rest.get(i).ok_or_else(|| {
                            CmdError::new(WireErrorCode::InvalidArgument, "--name requires a value")
                        })?;
                        name = Some(val.clone());
                    }
                    "--scope" => {
                        i += 1;
                        let val = rest.get(i).ok_or_else(|| {
                            CmdError::new(
                                WireErrorCode::InvalidArgument,
                                "--scope requires read-write, read-only, or write-only",
                            )
                        })?;
                        scope = InboxTokenScope::from_str(val)
                            .map_err(|msg| CmdError::new(WireErrorCode::InvalidArgument, msg))?;
                    }
                    "--url" => {
                        i += 1;
                        let val = rest.get(i).ok_or_else(|| {
                            CmdError::new(WireErrorCode::InvalidArgument, "--url requires a URL")
                        })?;
                        let clean = validate_base_url(val).ok_or_else(|| {
                            CmdError::new(
                                WireErrorCode::InvalidArgument,
                                "--url must be a clean http:// or https:// base URL without query or fragment",
                            )
                        })?;
                        public_url = Some(clean);
                    }
                    other => {
                        return Err(CmdError::new(
                            WireErrorCode::InvalidArgument,
                            format!("unknown flag for `shelf inbox token create`: {other}"),
                        ));
                    }
                }
                i += 1;
            }
            let Some(name) = name else {
                return Err(CmdError::new(
                    WireErrorCode::InvalidArgument,
                    "--name is required (for example: shelf inbox token create --name \"OnePlus\")",
                ));
            };
            let clean_name = validate_token_name(&name)
                .map_err(|msg| CmdError::new(WireErrorCode::InvalidArgument, msg))?;
            let created = store.create_inbox_token(&clean_name, scope, &SystemClock)?;
            let setup_url = public_url
                .as_deref()
                .map(|base| format!("{base}/#token={}", created.token));
            Ok(json!({
                "id": created.record.id,
                "name": created.record.name,
                "scope": created.record.scope,
                "created_at_ms": created.record.created_at_ms,
                "token": created.token,
                "setup_url": setup_url,
                "note": "Token is shown once; Shelf stores only its BLAKE3 hash."
            }))
        }
        "list" => {
            let mut include_revoked = false;
            for arg in rest {
                match arg.as_str() {
                    "--all" => include_revoked = true,
                    "--json" => {}
                    other => {
                        return Err(CmdError::new(
                            WireErrorCode::InvalidArgument,
                            format!("unknown flag for `shelf inbox token list`: {other}"),
                        ));
                    }
                }
            }
            let tokens: Vec<PublicTokenView> = store
                .list_inbox_tokens(include_revoked)?
                .into_iter()
                .map(PublicTokenView::from)
                .collect();
            Ok(json!({
                "count": tokens.len(),
                "tokens": tokens,
            }))
        }
        "revoke" => {
            let mut targets: Vec<&str> = Vec::new();
            for arg in rest {
                if arg == "--json" {
                    continue;
                }
                targets.push(arg.as_str());
            }
            let Some(&target) = targets.first() else {
                return Err(CmdError::new(
                    WireErrorCode::InvalidArgument,
                    "usage: shelf inbox token revoke <tok_id | device-name>",
                ));
            };
            if targets.len() > 1 {
                return Err(CmdError::new(
                    WireErrorCode::InvalidArgument,
                    format!("unexpected extra argument: {}", targets[1]),
                ));
            }
            match store.revoke_inbox_token(target, &SystemClock)? {
                RevokeInboxOutcome::Revoked(record) => Ok(json!({
                    "revoked": PublicTokenView::from(record),
                })),
                RevokeInboxOutcome::NotFound => Err(CmdError::new(
                    WireErrorCode::NotFound,
                    format!("no active inbox token matches {target:?}"),
                )),
                RevokeInboxOutcome::Ambiguous(records) => {
                    let ids: Vec<String> = records
                        .into_iter()
                        .map(|r| format!("{} ({})", r.id, r.scope))
                        .collect();
                    Err(CmdError::new(
                        WireErrorCode::InvalidArgument,
                        format!(
                            "multiple active tokens share that name; pass an explicit ID: {}",
                            ids.join(", ")
                        ),
                    ))
                }
            }
        }
        other => Err(CmdError::new(
            WireErrorCode::InvalidArgument,
            format!("unknown token subcommand {other:?}; expected create, list, or revoke"),
        )),
    }
}

/// Safe public view of a token record (never exposes the hash or plaintext secret).
#[derive(Debug, Serialize)]
struct PublicTokenView {
    id: String,
    name: String,
    scope: InboxTokenScope,
    created_at_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_used_at_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    revoked_at_ms: Option<u64>,
    active: bool,
}

impl From<InboxTokenRecord> for PublicTokenView {
    fn from(r: InboxTokenRecord) -> Self {
        let active = r.is_active();
        Self {
            id: r.id,
            name: r.name,
            scope: r.scope,
            created_at_ms: r.created_at_ms,
            last_used_at_ms: r.last_used_at_ms,
            revoked_at_ms: r.revoked_at_ms,
            active,
        }
    }
}

fn run_serve(data_dir: &Path, device_id: &DeviceId, args: &[String]) -> Result<Value, CmdError> {
    let mut bind = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), DEFAULT_INBOX_PORT);
    let mut allow_insecure_http = false;
    let mut duration_secs: Option<u64> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => {}
            "--bind" => {
                i += 1;
                let raw = args.get(i).ok_or_else(|| {
                    CmdError::new(WireErrorCode::InvalidArgument, "--bind requires IP:PORT")
                })?;
                bind = raw.parse::<SocketAddr>().map_err(|_| {
                    CmdError::new(
                        WireErrorCode::InvalidArgument,
                        format!("invalid --bind address: {raw}"),
                    )
                })?;
            }
            "--allow-insecure-http" => {
                allow_insecure_http = true;
            }
            "--duration-secs" => {
                i += 1;
                let raw = args.get(i).ok_or_else(|| {
                    CmdError::new(
                        WireErrorCode::InvalidArgument,
                        "--duration-secs requires an integer",
                    )
                })?;
                let secs = raw.parse::<u64>().map_err(|_| {
                    CmdError::new(
                        WireErrorCode::InvalidArgument,
                        format!("invalid --duration-secs: {raw}"),
                    )
                })?;
                duration_secs = Some(secs);
            }
            other => {
                return Err(CmdError::new(
                    WireErrorCode::InvalidArgument,
                    format!("unknown flag for `shelf inbox serve`: {other}"),
                ));
            }
        }
        i += 1;
    }

    if !bind.ip().is_loopback() && !allow_insecure_http {
        return Err(CmdError::new(
            WireErrorCode::PolicyDenied,
            format!(
                "refusing to bind plaintext HTTP on non-loopback address {bind}; bind 127.0.0.1:{DEFAULT_INBOX_PORT} behind `tailscale serve --bg --https=8445 http://127.0.0.1:{DEFAULT_INBOX_PORT}` or pass --allow-insecure-http explicitly"
            ),
        ));
    }

    let mut cfg = StoreConfig::new(data_dir.to_path_buf());
    cfg.sqlite_cache_kib = INBOX_SQLITE_CACHE_KIB;
    cfg.mmap_bytes = 0;
    let store = ShelfStore::open(&cfg, device_id.clone())?;

    let state = Arc::new(InboxState::new(
        store,
        data_dir.to_path_buf(),
        device_id.clone(),
        Arc::new(SystemClock),
    ));

    let rt = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(4)
        .enable_all()
        .build()
        .map_err(|e| {
            CmdError::new(
                WireErrorCode::Internal,
                format!("tokio runtime failed: {e}"),
            )
        })?;

    let bound_addr = rt.block_on(async move {
        let listener = TcpListener::bind(bind).await.map_err(|e| {
            CmdError::new(WireErrorCode::Internal, format!("failed to bind {bind}: {e}"))
        })?;
        let local_addr = listener.local_addr().map_err(|e| {
            CmdError::new(WireErrorCode::Internal, format!("local_addr failed: {e}"))
        })?;
        if !local_addr.ip().is_loopback() {
            eprintln!(
                "shelf inbox: WARNING serving plaintext HTTP on {local_addr} (--allow-insecure-http)"
            );
        }
        eprintln!("shelf inbox: listening on http://{local_addr}");
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        if let Some(secs) = duration_secs {
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(secs)).await;
                shutdown_tx.send_replace(true);
            });
        }
        serve_inbox(listener, state, shutdown_rx).await;
        Ok::<SocketAddr, CmdError>(local_addr)
    })?;

    Ok(json!({
        "served": true,
        "bind": bound_addr.to_string(),
    }))
}

#[derive(Debug, Clone)]
struct IdempotencyEntry {
    composite_key: String,
    payload_digest: [u8; 32],
    item_id: ItemId,
    kind: ContentKind,
    byte_size: u64,
}

enum IdempotencyHit {
    Miss,
    Match(IdempotencyEntry),
    Conflict,
}

/// Shared state for a running `shelf inbox` HTTP server.
pub struct InboxState {
    pub store: Mutex<ShelfStore>,
    pub data_dir: PathBuf,
    pub device_id: DeviceId,
    pub clock: Arc<dyn Clock + Send + Sync>,
    upload_permits: Arc<Semaphore>,
    idempotency: Mutex<VecDeque<IdempotencyEntry>>,
}

impl std::fmt::Debug for InboxState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InboxState")
            .field("data_dir", &self.data_dir)
            .field("device_id", &self.device_id)
            .finish_non_exhaustive()
    }
}

impl InboxState {
    /// Creates an [`InboxState`] with a custom [`Clock`] (used by tests and `shelf inbox serve`).
    pub fn new(
        store: ShelfStore,
        data_dir: PathBuf,
        device_id: DeviceId,
        clock: Arc<dyn Clock + Send + Sync>,
    ) -> Self {
        Self {
            store: Mutex::new(store),
            data_dir,
            device_id,
            clock,
            upload_permits: Arc::new(Semaphore::new(MAX_CONCURRENT_UPLOADS)),
            idempotency: Mutex::new(VecDeque::new()),
        }
    }

    fn lookup_idempotency(&self, token_id: &str, key: &str, digest: &[u8; 32]) -> IdempotencyHit {
        let composite = format!("{token_id}:{key}");
        let guard = self
            .idempotency
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match guard.iter().rev().find(|e| e.composite_key == composite) {
            None => IdempotencyHit::Miss,
            Some(entry) if &entry.payload_digest == digest => IdempotencyHit::Match(entry.clone()),
            Some(_) => IdempotencyHit::Conflict,
        }
    }

    fn record_idempotency(
        &self,
        token_id: &str,
        key: &str,
        payload_digest: [u8; 32],
        item_id: ItemId,
        kind: ContentKind,
        byte_size: u64,
    ) {
        let composite = format!("{token_id}:{key}");
        let mut guard = self
            .idempotency
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.retain(|e| e.composite_key != composite);
        if guard.len() >= MAX_IDEMPOTENCY_CACHE {
            guard.pop_front();
        }
        guard.push_back(IdempotencyEntry {
            composite_key: composite,
            payload_digest,
            item_id,
            kind,
            byte_size,
        });
    }
}

/// Runs the bounded HTTP/1.1 inbox accept loop until `shutdown` flips to `true`.
pub async fn serve_inbox(
    listener: TcpListener,
    state: Arc<InboxState>,
    mut shutdown: watch::Receiver<bool>,
) {
    let permits = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNS));

    loop {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                let (stream, _) = match accepted {
                    Ok(pair) => pair,
                    Err(err) => {
                        eprintln!("shelf inbox: accept error: {err}");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                };
                let Ok(permit) = Arc::clone(&permits).try_acquire_owned() else {
                    drop(stream);
                    continue;
                };
                let conn_state = Arc::clone(&state);
                let mut conn_shutdown = shutdown.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let io = TokioIo::new(stream);
                    let service = service_fn(move |req| {
                        let req_state = Arc::clone(&conn_state);
                        async move {
                            Ok::<Response<Full<Bytes>>, Infallible>(handle_request(req, req_state).await)
                        }
                    });
                    let mut builder = http1::Builder::new();
                    builder
                        .timer(TokioTimer::new())
                        .header_read_timeout(HEADER_READ_TIMEOUT)
                        .max_headers(64)
                        .max_buf_size(MAX_CONN_BUF_BYTES)
                        .keep_alive(true);
                    let conn = builder.serve_connection(io, service);
                    tokio::pin!(conn);
                    let deadline = tokio::time::sleep(CONNECTION_MAX_LIFETIME);
                    tokio::pin!(deadline);
                    tokio::select! {
                        res = &mut conn => {
                            drop(res);
                        }
                        _ = &mut deadline => {
                            conn.as_mut().graceful_shutdown();
                            drop(timeout(Duration::from_secs(2), &mut conn).await);
                        }
                        _ = conn_shutdown.changed() => {
                            conn.as_mut().graceful_shutdown();
                            drop(timeout(Duration::from_secs(2), &mut conn).await);
                        }
                    }
                });
            }
        }
    }
}

async fn handle_request(req: Request<Incoming>, state: Arc<InboxState>) -> Response<Full<Bytes>> {
    let method = req.method().clone();
    let path = req.uri().path().to_owned();
    let query_raw = req.uri().query().unwrap_or("").to_owned();

    // Reject overly large combined header blocks cleanly before parsing further.
    let header_bytes: usize = req
        .headers()
        .iter()
        .map(|(k, v)| k.as_str().len() + v.as_bytes().len() + 4)
        .sum();
    if header_bytes > MAX_HEADER_BYTES {
        return json_response(
            StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE,
            &json!({ "error": "headers_too_large", "message": "request headers exceed 16 KiB limit" }),
            &[],
        );
    }

    // Stage 1 hard rule: phone tokens can never delete or mutate existing clips.
    if matches!(method, Method::DELETE | Method::PUT | Method::PATCH) {
        return json_response(
            StatusCode::METHOD_NOT_ALLOWED,
            &json!({
                "error": "method_not_allowed",
                "message": "inbox tokens cannot delete or modify existing clips"
            }),
            &[(ALLOW, HeaderValue::from_static("GET, POST"))],
        );
    }

    // Public static UI shell and unauthenticated liveness check (zero clip metadata or counts).
    if method == Method::GET {
        match path.as_str() {
            "/" => return static_response(UI_HTML.as_bytes(), "text/html; charset=utf-8", true),
            "/app.css" => {
                return static_response(UI_CSS.as_bytes(), "text/css; charset=utf-8", false);
            }
            "/app.js" => {
                return static_response(
                    UI_JS.as_bytes(),
                    "application/javascript; charset=utf-8",
                    false,
                );
            }
            "/manifest.webmanifest" => {
                return static_response(
                    UI_MANIFEST.as_bytes(),
                    "application/manifest+json; charset=utf-8",
                    false,
                );
            }
            "/icon.svg" => {
                return static_response(UI_ICON_SVG.as_bytes(), "image/svg+xml", false);
            }
            "/health" => {
                return json_response(
                    StatusCode::OK,
                    &json!({ "ok": true, "service": "shelf-inbox" }),
                    &[],
                );
            }
            _ => {}
        }
    }

    // All API and clip-media endpoints require a valid active `Authorization: Bearer shf_...`.
    let bearer = extract_bearer(req.headers().get(AUTHORIZATION));
    let Some(candidate) = bearer else {
        return unauthorized("missing Authorization: Bearer token");
    };

    let auth_state = Arc::clone(&state);
    let candidate_for_auth = candidate.clone();
    let auth_result = tokio::task::spawn_blocking(move || {
        let mut store = auth_state
            .store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let record = store.verify_inbox_token(&candidate_for_auth)?;
        if let Some(ref tok) = record {
            let now = auth_state.clock.now_unix_ms();
            let stale = tok
                .last_used_at_ms
                .is_none_or(|prev| now.saturating_sub(prev) >= TOUCH_INTERVAL_MS);
            if stale {
                drop(store.touch_inbox_token(
                    &tok.id,
                    TOUCH_INTERVAL_MS,
                    auth_state.clock.as_ref(),
                ));
            }
        }
        Ok::<Option<InboxTokenRecord>, shelf_store::StoreError>(record)
    })
    .await;

    let token = match auth_result {
        Ok(Ok(Some(record))) => record,
        Ok(Ok(None)) => return unauthorized("invalid or revoked device token"),
        Ok(Err(err)) => return internal_error("auth_check", &err),
        Err(err) => return internal_error("auth_join", &err),
    };

    match (method, path.as_str()) {
        (Method::GET, "/now") => {
            if !token.scope.can_read() {
                return forbidden(&token, "token scope does not permit reading clips");
            }
            let accept_plain = req
                .headers()
                .get(ACCEPT)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|s| s.contains("text/plain") && !s.contains("application/json"));
            let params = match parse_query_params(&query_raw) {
                Ok(p) => p,
                Err(msg) => return bad_request(&msg),
            };
            let want_text = match params.get("format").map(String::as_str) {
                Some("text") => true,
                Some("json") => false,
                Some(other) => {
                    return bad_request(&format!(
                        "invalid format {other:?}; expected json or text"
                    ));
                }
                None => accept_plain,
            };
            handle_now(state, token, want_text).await
        }
        (Method::GET, "/search") => {
            if !token.scope.can_read() {
                return forbidden(&token, "token scope does not permit searching clips");
            }
            let params = match parse_query_params(&query_raw) {
                Ok(p) => p,
                Err(msg) => return bad_request(&msg),
            };
            handle_search(state, params).await
        }
        (Method::POST, "/clip") => {
            if !token.scope.can_write() {
                return forbidden(&token, "token scope does not permit adding clips");
            }
            handle_post_clip(req, state, token, candidate).await
        }
        (Method::GET, p) if p.starts_with("/item/") => {
            if !token.scope.can_read() {
                return forbidden(&token, "token scope does not permit reading clips");
            }
            let tail = &p["/item/".len()..];
            if let Some(id_str) = tail.strip_suffix("/thumb") {
                handle_item_thumb(state, id_str.to_owned()).await
            } else if let Some(id_str) = tail.strip_suffix("/raw") {
                handle_item_raw(state, id_str.to_owned()).await
            } else if !tail.contains('/') && !tail.is_empty() {
                handle_item_detail(state, tail.to_owned()).await
            } else {
                not_found_json("unknown item route")
            }
        }
        _ => not_found_json("route not found"),
    }
}

async fn handle_now(
    state: Arc<InboxState>,
    token: InboxTokenRecord,
    want_text: bool,
) -> Response<Full<Bytes>> {
    let res = tokio::task::spawn_blocking(move || {
        let store = state
            .store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let policy = phone_read_policy(&store)?;
        let Some(item) = store.latest_item(None, Some(&policy))? else {
            return Ok::<NowOutcome, shelf_store::StoreError>(NowOutcome::Empty);
        };
        if want_text {
            let presence = presence_label(store.item_presence(&item));
            let text = read_item_plain_text(&store, &item, ITEM_INLINE_TEXT_BYTES)?;
            return Ok(match text {
                Some((s, truncated)) => NowOutcome::PlainText {
                    text: s,
                    truncated,
                    id: item.id,
                    kind: item.kind,
                },
                None => NowOutcome::NoPlainText {
                    kind: item.kind,
                    presence,
                },
            });
        }
        let view = build_item_view(&store, &item, Some(NOW_INLINE_TEXT_BYTES), true)?;
        Ok(NowOutcome::Json(view))
    })
    .await;

    match res {
        Ok(Ok(NowOutcome::Empty)) if want_text => empty_no_content(None, None),
        Ok(Ok(NowOutcome::NoPlainText { kind, presence })) => {
            empty_no_content(Some(kind), Some(presence))
        }
        Ok(Ok(NowOutcome::PlainText {
            text,
            truncated,
            id,
            kind,
        })) => {
            let mut resp = Response::new(Full::new(Bytes::from(text)));
            *resp.status_mut() = StatusCode::OK;
            apply_security_headers(resp.headers_mut(), false);
            resp.headers_mut().insert(
                CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            );
            if let Ok(val) = HeaderValue::from_str(&id.to_string()) {
                resp.headers_mut()
                    .insert(HeaderName::from_static("x-shelf-item-id"), val);
            }
            resp.headers_mut().insert(
                HeaderName::from_static("x-shelf-kind"),
                HeaderValue::from_static(kind.as_str()),
            );
            if truncated {
                resp.headers_mut().insert(
                    HeaderName::from_static("x-shelf-truncated"),
                    HeaderValue::from_static("true"),
                );
            }
            resp
        }
        Ok(Ok(NowOutcome::Empty)) => json_response(
            StatusCode::OK,
            &json!({
                "device": token.name,
                "scope": token.scope,
                "item": Value::Null,
            }),
            &[],
        ),
        Ok(Ok(NowOutcome::Json(item))) => json_response(
            StatusCode::OK,
            &json!({
                "device": token.name,
                "scope": token.scope,
                "item": item,
            }),
            &[],
        ),
        Ok(Err(err)) => internal_error("now", &err),
        Err(err) => internal_error("now_join", &err),
    }
}

enum NowOutcome {
    Empty,
    NoPlainText {
        kind: ContentKind,
        presence: &'static str,
    },
    PlainText {
        text: String,
        truncated: bool,
        id: ItemId,
        kind: ContentKind,
    },
    Json(Box<InboxItemView>),
}

async fn handle_search(
    state: Arc<InboxState>,
    params: HashMap<String, String>,
) -> Response<Full<Bytes>> {
    let query_text = params.get("q").cloned().unwrap_or_default();
    let kind = match params
        .get("kind")
        .map(String::as_str)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match ContentKind::from_str(&raw.to_ascii_lowercase()) {
            Ok(k) => Some(k),
            Err(_) => {
                return bad_request(
                    "invalid kind; expected text, code, link, image, file, or colour",
                );
            }
        },
        None => None,
    };
    let limit = match params.get("limit") {
        Some(raw) => match raw.parse::<usize>() {
            Ok(n) if (1..=MAX_SEARCH_LIMIT).contains(&n) => n,
            _ => {
                return bad_request(&format!(
                    "limit must be an integer between 1 and {MAX_SEARCH_LIMIT}"
                ));
            }
        },
        None => DEFAULT_SEARCH_LIMIT,
    };
    let cursor = match params.get("cursor").filter(|s| !s.is_empty()) {
        Some(raw) => match SearchCursor::decode(raw) {
            Some(c) => Some(c),
            None => return bad_request("invalid pagination cursor"),
        },
        None => None,
    };

    let res = tokio::task::spawn_blocking(move || {
        let store = state
            .store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let policy = phone_read_policy(&store)?;
        let mut parsed = store.parse_query(&query_text, state.clock.as_ref())?;
        if let Some(k) = kind {
            parsed.kind = Some(k);
        }
        let page = store.search_for_agent_after(&parsed, &policy, limit, cursor)?;
        let mut items = Vec::with_capacity(page.items.len());
        for item in &page.items {
            items.push(*build_item_view(&store, item, None, false)?);
        }
        Ok::<(Vec<InboxItemView>, Option<String>), shelf_store::StoreError>((
            items,
            page.next.map(|c| c.encode()),
        ))
    })
    .await;

    match res {
        Ok(Ok((items, next_cursor))) => json_response(
            StatusCode::OK,
            &json!({
                "count": items.len(),
                "items": items,
                "has_more": next_cursor.is_some(),
                "next_cursor": next_cursor,
            }),
            &[],
        ),
        Ok(Err(err)) => internal_error("search", &err),
        Err(err) => internal_error("search_join", &err),
    }
}

async fn handle_item_detail(state: Arc<InboxState>, id_str: String) -> Response<Full<Bytes>> {
    let Ok(item_id) = ItemId::from_str(&id_str) else {
        return bad_request("invalid clip UUID");
    };
    let res = tokio::task::spawn_blocking(move || {
        let store = state
            .store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(item) = load_phone_visible_item(&store, item_id)? else {
            return Ok::<Option<InboxItemView>, shelf_store::StoreError>(None);
        };
        let view = build_item_view(&store, &item, Some(ITEM_INLINE_TEXT_BYTES), true)?;
        Ok(Some(*view))
    })
    .await;

    match res {
        Ok(Ok(Some(view))) => json_response(StatusCode::OK, &json!(view), &[]),
        Ok(Ok(None)) => not_found_json("clip not found"),
        Ok(Err(err)) => internal_error("item_detail", &err),
        Err(err) => internal_error("item_detail_join", &err),
    }
}

async fn handle_item_thumb(state: Arc<InboxState>, id_str: String) -> Response<Full<Bytes>> {
    let Ok(item_id) = ItemId::from_str(&id_str) else {
        return bad_request("invalid clip UUID");
    };
    let res = tokio::task::spawn_blocking(move || {
        let store = state
            .store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(item) = load_phone_visible_item(&store, item_id)? else {
            return Ok::<Option<Vec<u8>>, shelf_store::StoreError>(None);
        };
        let Some(hash) = item_thumb_hash(&item) else {
            return Ok(None);
        };
        store.blobs().get_thumb(hash)
    })
    .await;

    match res {
        Ok(Ok(Some(bytes))) => {
            let mut resp = Response::new(Full::new(Bytes::from(bytes)));
            *resp.status_mut() = StatusCode::OK;
            apply_security_headers(resp.headers_mut(), false);
            resp.headers_mut()
                .insert(CONTENT_TYPE, HeaderValue::from_static("image/webp"));
            resp
        }
        Ok(Ok(None)) => not_found_json("thumbnail not found"),
        Ok(Err(err)) => internal_error("item_thumb", &err),
        Err(err) => internal_error("item_thumb_join", &err),
    }
}

enum RawReadOutcome {
    Found {
        bytes: Vec<u8>,
        mime: String,
        short_id: String,
    },
    TooLarge,
    NotFound,
}

async fn handle_item_raw(state: Arc<InboxState>, id_str: String) -> Response<Full<Bytes>> {
    let Ok(item_id) = ItemId::from_str(&id_str) else {
        return bad_request("invalid clip UUID");
    };
    let res = tokio::task::spawn_blocking(move || {
        let store = state
            .store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(item) = load_phone_visible_item(&store, item_id)? else {
            return Ok::<RawReadOutcome, shelf_store::StoreError>(RawReadOutcome::NotFound);
        };
        let Some(rep) = primary_representation(&item) else {
            return Ok(RawReadOutcome::NotFound);
        };
        if rep.byte_size > MAX_MEDIA_BODY_BYTES as u64 {
            return Ok(RawReadOutcome::TooLarge);
        }
        let Some((bytes, truncated)) =
            store.content_prefix(item.id, rep.blob_hash, MAX_MEDIA_BODY_BYTES)?
        else {
            return Ok(RawReadOutcome::NotFound);
        };
        if truncated {
            return Ok(RawReadOutcome::TooLarge);
        }
        Ok(RawReadOutcome::Found {
            bytes,
            mime: rep.mime.clone(),
            short_id: short_id(item.id),
        })
    })
    .await;

    match res {
        Ok(Ok(RawReadOutcome::Found {
            bytes,
            mime,
            short_id: sid,
        })) => {
            let (safe_mime, ext, attachment) = safe_download_mime(&mime);
            let mut resp = Response::new(Full::new(Bytes::from(bytes)));
            *resp.status_mut() = StatusCode::OK;
            apply_security_headers(resp.headers_mut(), false);
            resp.headers_mut()
                .insert(CONTENT_TYPE, HeaderValue::from_static(safe_mime));
            if attachment {
                let disp = format!("attachment; filename=\"shelf-{sid}.{ext}\"");
                if let Ok(hv) = HeaderValue::from_str(&disp) {
                    resp.headers_mut().insert(CONTENT_DISPOSITION, hv);
                }
            }
            resp
        }
        Ok(Ok(RawReadOutcome::TooLarge)) => json_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            &json!({
                "error": "payload_too_large",
                "message": "clip exceeds 16 MiB mobile download limit"
            }),
            &[],
        ),
        Ok(Ok(RawReadOutcome::NotFound)) => {
            not_found_json("clip bytes unavailable on this machine")
        }
        Ok(Err(err)) => internal_error("item_raw", &err),
        Err(err) => internal_error("item_raw_join", &err),
    }
}

#[derive(Debug, Deserialize)]
struct JsonClipInput {
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    base64: Option<String>,
    #[serde(default)]
    mime: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    save: bool,
    #[serde(default)]
    idempotency_key: Option<String>,
}

enum PostWriteOutcome {
    View {
        view: Box<InboxItemView>,
        deduplicated: bool,
        notify_id: Option<ItemId>,
    },
    MinimalReceipt {
        id: ItemId,
        kind: ContentKind,
        byte_size: u64,
        notify_id: Option<ItemId>,
    },
    IdempotencyConflict,
    IdempotencyGone,
    TokenRevoked,
    Empty,
}

async fn handle_post_clip(
    req: Request<Incoming>,
    state: Arc<InboxState>,
    token: InboxTokenRecord,
    raw_bearer: String,
) -> Response<Full<Bytes>> {
    let raw_ct = req
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("text/plain")
        .to_owned();
    let media_type = raw_ct
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    let header_title = req
        .headers()
        .get("x-shelf-title")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let header_url = req
        .headers()
        .get("x-shelf-source-url")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let header_save = req
        .headers()
        .get("x-shelf-save")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            let trimmed = v.trim();
            trimmed == "1" || trimmed.eq_ignore_ascii_case("true")
        });
    let header_idem = req
        .headers()
        .get("x-shelf-idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);

    let max_body = match media_type.as_str() {
        "text/plain" | "" => MAX_TEXT_BODY_BYTES,
        "application/json" => MAX_JSON_BODY_BYTES,
        "image/png" | "image/jpeg" | "image/webp" | "image/gif" => MAX_MEDIA_BODY_BYTES,
        _ => {
            return json_response(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                &json!({
                    "error": "unsupported_media_type",
                    "message": format!("unsupported Content-Type {media_type:?}; use text/plain, application/json, image/png, image/jpeg, image/webp, or image/gif")
                }),
                &[],
            );
        }
    };

    // Bound simultaneous large upload buffers across connections.
    let Ok(upload_permit) = timeout(
        Duration::from_secs(5),
        Arc::clone(&state.upload_permits).acquire_owned(),
    )
    .await
    else {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({
                "error": "busy",
                "message": "too many concurrent uploads; retry shortly"
            }),
            &[],
        );
    };
    let Ok(_upload_permit) = upload_permit else {
        return internal_error("upload_permit", &"upload semaphore closed");
    };

    let limited = Limited::new(req.into_body(), max_body);
    let body_bytes = match timeout(BODY_READ_TIMEOUT, limited.collect()).await {
        Ok(Ok(collected)) => collected.to_bytes(),
        Ok(Err(err)) => {
            if err.downcast_ref::<LengthLimitError>().is_some() {
                return json_response(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    &json!({
                        "error": "payload_too_large",
                        "message": format!("payload exceeds {} byte limit", max_body)
                    }),
                    &[],
                );
            }
            return bad_request(&format!("failed to read request body: {err}"));
        }
        Err(_) => {
            return json_response(
                StatusCode::REQUEST_TIMEOUT,
                &json!({
                    "error": "request_timeout",
                    "message": "timed out reading request body"
                }),
                &[],
            );
        }
    };

    if body_bytes.is_empty() {
        return bad_request("request body must not be empty");
    }

    let parsed_clip = match parse_clip_payload(
        &media_type,
        &body_bytes,
        header_title,
        header_url,
        header_save,
        header_idem,
    ) {
        Ok(p) => p,
        Err((status, msg)) => {
            return json_response(
                status,
                &json!({ "error": "invalid_clip", "message": msg }),
                &[],
            );
        }
    };
    let payload_digest = parsed_clip.digest();
    let submitted_bytes = parsed_clip
        .representations
        .first()
        .map_or(0, |r| r.bytes.len() as u64);

    let write_state = Arc::clone(&state);
    let can_read = token.scope.can_read();
    let res = tokio::task::spawn_blocking(move || {
        let mut store = write_state
            .store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        // Re-verify token is still active after body streaming (up to 30s).
        let Some(fresh_tok) = store.verify_inbox_token(&raw_bearer)? else {
            return Ok::<PostWriteOutcome, shelf_store::StoreError>(PostWriteOutcome::TokenRevoked);
        };
        if !fresh_tok.scope.can_write() {
            return Ok(PostWriteOutcome::TokenRevoked);
        }

        // Atomic idempotency check inside `store.lock()` so concurrent retries serialize cleanly.
        if let Some(ref key) = parsed_clip.idempotency_key {
            match write_state.lookup_idempotency(&token.id, key, &payload_digest) {
                IdempotencyHit::Conflict => return Ok(PostWriteOutcome::IdempotencyConflict),
                IdempotencyHit::Match(entry) => {
                    if !can_read {
                        return Ok(PostWriteOutcome::MinimalReceipt {
                            id: entry.item_id,
                            kind: entry.kind,
                            byte_size: entry.byte_size,
                            notify_id: None,
                        });
                    }
                    let Some(item) = store.get_item(entry.item_id)? else {
                        return Ok(PostWriteOutcome::IdempotencyGone);
                    };
                    if item.deleted_at_ms.is_some() {
                        return Ok(PostWriteOutcome::IdempotencyGone);
                    }
                    let policy = phone_read_policy(&store)?;
                    if !policy.can_read_item(
                        item.is_local_only,
                        item.source_app.as_ref().map(|a| a.bundle_id.as_str()),
                    ) {
                        return Ok(PostWriteOutcome::MinimalReceipt {
                            id: entry.item_id,
                            kind: entry.kind,
                            byte_size: entry.byte_size,
                            notify_id: None,
                        });
                    }
                    let view = build_item_view(&store, &item, Some(NOW_INLINE_TEXT_BYTES), true)?;
                    return Ok(PostWriteOutcome::View {
                        view,
                        deduplicated: true,
                        notify_id: None,
                    });
                }
                IdempotencyHit::Miss => {}
            }
        }

        let slug = slugify_device(&token.name);
        let id_suffix = token.id.strip_prefix("tok_").unwrap_or(&token.id);
        let bundle_id = format!("phone.{slug}.{id_suffix}");
        let source = IngestSourceApp {
            bundle_id: bundle_id.clone(),
            name: token.name.clone(),
            accent_argb: None,
            icon_png: None,
        };
        let actor = ActorMeta {
            kind: ActorKind::Human,
            attestation: ActorAttestation::PeerAsserted,
            name: Some(token.name.clone()),
            bundle_id: Some(bundle_id.clone()),
        };
        let ingest_options = IngestOptions {
            title_override: parsed_clip.title,
            mark_saved: parsed_clip.save,
            force_local_only: false,
            bypass_privacy_policy: true,
            defer_thumbnail: false,
        };
        let pasteboard_items = [parsed_clip.representations];
        let outcome = ingest_clipboard_items_with_provenance(
            &mut store,
            &pasteboard_items,
            Some(&source),
            &PrivacyPolicy::default(),
            &write_state.device_id,
            write_state.clock.as_ref(),
            &IngestMeta {
                options: &ingest_options,
                actor: Some(&actor),
                provenance: None,
            },
        )?;
        let IngestOutcome::Stored {
            item, deduplicated, ..
        } = outcome
        else {
            return Ok(PostWriteOutcome::Empty);
        };
        let event_kind = if deduplicated {
            ClipEventKind::CopiedAgain
        } else {
            ClipEventKind::Copied
        };
        drop(store.record_event(&ClipEvent {
            at_ms: write_state.clock.now_unix_ms(),
            item_id: Some(item.id),
            kind: event_kind,
            app_bundle_id: Some(bundle_id),
            app_name: Some(token.name),
            detail: Some("inbox".to_owned()),
        }));
        if let Some(ref key) = parsed_clip.idempotency_key {
            write_state.record_idempotency(
                &token.id,
                key,
                payload_digest,
                item.id,
                item.kind,
                submitted_bytes,
            );
        }

        // Write-only tokens and deductions matching blocked bundles never return pre-existing clip metadata.
        let policy = phone_read_policy(&store)?;
        let readable = can_read
            && policy.can_read_item(
                item.is_local_only,
                item.source_app.as_ref().map(|a| a.bundle_id.as_str()),
            );
        if !readable {
            return Ok(PostWriteOutcome::MinimalReceipt {
                id: item.id,
                kind: item.kind,
                byte_size: submitted_bytes,
                notify_id: Some(item.id),
            });
        }

        let view = build_item_view(&store, &item, Some(NOW_INLINE_TEXT_BYTES), true)?;
        Ok(PostWriteOutcome::View {
            view,
            deduplicated,
            notify_id: Some(item.id),
        })
    })
    .await;

    // Notify desktop listener outside `store.lock()` so `shelf.sock` IPC never blocks HTTP routes.
    match res {
        Ok(Ok(PostWriteOutcome::View {
            view,
            deduplicated,
            notify_id,
        })) => {
            let listener_notified = notify_id.is_some_and(|item_id| {
                notify_listener(
                    &state.data_dir,
                    &ShelfNotifyEvent::ItemStored {
                        item_id,
                        copied_live: false,
                    },
                )
            });
            json_response(
                if deduplicated {
                    StatusCode::OK
                } else {
                    StatusCode::CREATED
                },
                &json!({
                    "item": view,
                    "deduplicated": deduplicated,
                    "listener_notified": listener_notified,
                }),
                &[],
            )
        }
        Ok(Ok(PostWriteOutcome::MinimalReceipt {
            id,
            kind,
            byte_size,
            notify_id,
        })) => {
            let listener_notified = notify_id.is_some_and(|item_id| {
                notify_listener(
                    &state.data_dir,
                    &ShelfNotifyEvent::ItemStored {
                        item_id,
                        copied_live: false,
                    },
                )
            });
            json_response(
                StatusCode::CREATED,
                &json!({
                    "item": {
                        "id": id.to_string(),
                        "short_id": short_id(id),
                        "kind": kind,
                        "byte_size": byte_size,
                    },
                    "stored": true,
                    "listener_notified": listener_notified,
                }),
                &[],
            )
        }
        Ok(Ok(PostWriteOutcome::IdempotencyConflict)) => json_response(
            StatusCode::CONFLICT,
            &json!({
                "error": "idempotency_conflict",
                "message": "idempotency key was already used with a different clip payload"
            }),
            &[],
        ),
        Ok(Ok(PostWriteOutcome::IdempotencyGone)) => json_response(
            StatusCode::GONE,
            &json!({
                "error": "clip_deleted",
                "message": "clip previously created with this idempotency key has been deleted"
            }),
            &[],
        ),
        Ok(Ok(PostWriteOutcome::TokenRevoked)) => unauthorized("invalid or revoked device token"),
        Ok(Ok(PostWriteOutcome::Empty)) => bad_request("clip payload was empty or skipped"),
        Ok(Err(err)) => internal_error("post_clip", &err),
        Err(err) => internal_error("post_clip_join", &err),
    }
}

struct ParsedClip {
    representations: Vec<RawRepresentation>,
    title: Option<String>,
    save: bool,
    idempotency_key: Option<String>,
}

impl ParsedClip {
    fn digest(&self) -> [u8; 32] {
        let mut hasher = blake3::Hasher::new();
        for rep in &self.representations {
            hasher.update(rep.uti.as_bytes());
            hasher.update(&[0]);
            hasher.update(&(rep.bytes.len() as u64).to_le_bytes());
            hasher.update(&rep.bytes);
        }
        hasher.update(&[1]);
        if let Some(ref title) = self.title {
            hasher.update(title.as_bytes());
        }
        hasher.update(&[u8::from(self.save)]);
        *hasher.finalize().as_bytes()
    }
}

fn parse_clip_payload(
    media_type: &str,
    body: &[u8],
    header_title: Option<String>,
    header_url: Option<String>,
    header_save: bool,
    header_idem: Option<String>,
) -> Result<ParsedClip, (StatusCode, String)> {
    match media_type {
        "text/plain" | "" => {
            let text = std::str::from_utf8(body).map_err(|_| {
                (
                    StatusCode::BAD_REQUEST,
                    "text/plain body must be valid UTF-8".to_owned(),
                )
            })?;
            let title = clean_optional_title(header_title)?;
            let url = clean_optional_url(header_url)?;
            let idem = clean_optional_idempotency(header_idem)?;
            let mut reps = vec![RawRepresentation {
                uti: PLAIN_TEXT.to_owned(),
                bytes: text.as_bytes().to_vec(),
            }];
            if let Some(u) = url {
                reps.push(RawRepresentation {
                    uti: SOURCE_URL_UTI.to_owned(),
                    bytes: u.into_bytes(),
                });
            }
            Ok(ParsedClip {
                representations: reps,
                title,
                save: header_save,
                idempotency_key: idem,
            })
        }
        "image/png" | "image/jpeg" | "image/webp" | "image/gif" => {
            if !matches_image_magic(media_type, body) {
                return Err((
                    StatusCode::BAD_REQUEST,
                    format!("image bytes do not match declared {media_type} header"),
                ));
            }
            let uti = mime_to_uti(media_type).ok_or_else(|| {
                (
                    StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    format!("unsupported image type: {media_type}"),
                )
            })?;
            let title = clean_optional_title(header_title)?;
            let url = clean_optional_url(header_url)?;
            let idem = clean_optional_idempotency(header_idem)?;
            let mut reps = vec![RawRepresentation {
                uti: uti.to_owned(),
                bytes: body.to_vec(),
            }];
            if let Some(u) = url {
                reps.push(RawRepresentation {
                    uti: SOURCE_URL_UTI.to_owned(),
                    bytes: u.into_bytes(),
                });
            }
            Ok(ParsedClip {
                representations: reps,
                title,
                save: header_save,
                idempotency_key: idem,
            })
        }
        "application/json" => {
            let input: JsonClipInput = serde_json::from_slice(body)
                .map_err(|e| (StatusCode::BAD_REQUEST, format!("invalid JSON body: {e}")))?;
            let title = clean_optional_title(input.title.or(header_title))?;
            let url = clean_optional_url(input.url.or(header_url))?;
            let idem = clean_optional_idempotency(input.idempotency_key.or(header_idem))?;
            let save = input.save || header_save;
            let mut reps = match (input.text, input.base64) {
                (Some(text), None) => {
                    if text.is_empty() {
                        return Err((StatusCode::BAD_REQUEST, "text must not be empty".to_owned()));
                    }
                    if text.len() > MAX_TEXT_BODY_BYTES {
                        return Err((
                            StatusCode::PAYLOAD_TOO_LARGE,
                            format!("text exceeds {} byte limit", MAX_TEXT_BODY_BYTES),
                        ));
                    }
                    vec![RawRepresentation {
                        uti: PLAIN_TEXT.to_owned(),
                        bytes: text.into_bytes(),
                    }]
                }
                (None, Some(b64)) => {
                    let mime = input
                        .mime
                        .as_deref()
                        .unwrap_or("")
                        .trim()
                        .to_ascii_lowercase();
                    if !matches!(
                        mime.as_str(),
                        "image/png" | "image/jpeg" | "image/webp" | "image/gif" | "text/plain"
                    ) {
                        return Err((
                            StatusCode::UNSUPPORTED_MEDIA_TYPE,
                            "base64 clip requires mime of image/png, image/jpeg, image/webp, image/gif, or text/plain".to_owned(),
                        ));
                    }
                    let max_decoded = if mime == "text/plain" {
                        MAX_TEXT_BODY_BYTES
                    } else {
                        MAX_MEDIA_BODY_BYTES
                    };
                    let trimmed_b64 = b64.trim();
                    let max_encoded = max_decoded.div_ceil(3) * 4;
                    if trimmed_b64.len() > max_encoded {
                        return Err((
                            StatusCode::PAYLOAD_TOO_LARGE,
                            format!("base64 payload exceeds {max_decoded} decoded byte limit"),
                        ));
                    }
                    let decoded = BASE64_STANDARD.decode(trimmed_b64).map_err(|_| {
                        (
                            StatusCode::BAD_REQUEST,
                            "base64 payload is not valid base64".to_owned(),
                        )
                    })?;
                    if decoded.is_empty() {
                        return Err((
                            StatusCode::BAD_REQUEST,
                            "decoded base64 payload must not be empty".to_owned(),
                        ));
                    }
                    if decoded.len() > max_decoded {
                        return Err((
                            StatusCode::PAYLOAD_TOO_LARGE,
                            format!("decoded payload exceeds {max_decoded} byte limit"),
                        ));
                    }
                    if mime == "text/plain" {
                        if std::str::from_utf8(&decoded).is_err() {
                            return Err((
                                StatusCode::BAD_REQUEST,
                                "base64 text/plain payload must be valid UTF-8".to_owned(),
                            ));
                        }
                    } else if !matches_image_magic(&mime, &decoded) {
                        return Err((
                            StatusCode::BAD_REQUEST,
                            format!("decoded bytes do not match declared {mime} header"),
                        ));
                    }
                    let uti = mime_to_uti(&mime).unwrap_or(PLAIN_TEXT);
                    vec![RawRepresentation {
                        uti: uti.to_owned(),
                        bytes: decoded,
                    }]
                }
                (Some(_), Some(_)) => {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        "provide either text or base64, not both".to_owned(),
                    ));
                }
                (None, None) => {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        "JSON body requires either text or base64".to_owned(),
                    ));
                }
            };
            if let Some(u) = url {
                reps.push(RawRepresentation {
                    uti: SOURCE_URL_UTI.to_owned(),
                    bytes: u.into_bytes(),
                });
            }
            Ok(ParsedClip {
                representations: reps,
                title,
                save,
                idempotency_key: idem,
            })
        }
        other => Err((
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            format!("unsupported Content-Type: {other}"),
        )),
    }
}

fn matches_image_magic(mime: &str, bytes: &[u8]) -> bool {
    match mime {
        "image/png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "image/jpeg" => bytes.starts_with(b"\xFF\xD8\xFF"),
        "image/webp" => bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP",
        "image/gif" => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
        _ => false,
    }
}

fn clean_optional_title(raw: Option<String>) -> Result<Option<String>, (StatusCode, String)> {
    let Some(s) = raw else {
        return Ok(None);
    };
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > MAX_TITLE_CHARS {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("title must be at most {MAX_TITLE_CHARS} characters"),
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err((
            StatusCode::BAD_REQUEST,
            "title must not contain control characters".to_owned(),
        ));
    }
    Ok(Some(trimmed.to_owned()))
}

fn validate_http_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_URL_BYTES {
        return None;
    }
    let parsed = Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return None;
    }
    Some(parsed.to_string())
}

fn validate_base_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_URL_BYTES {
        return None;
    }
    let parsed = Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().is_none()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    Some(parsed.as_str().trim_end_matches('/').to_owned())
}

fn clean_optional_url(raw: Option<String>) -> Result<Option<String>, (StatusCode, String)> {
    let Some(s) = raw else {
        return Ok(None);
    };
    if s.trim().is_empty() {
        return Ok(None);
    }
    validate_http_url(&s).map(Some).ok_or_else(|| {
        (
            StatusCode::BAD_REQUEST,
            "source URL must be a valid http:// or https:// URL".to_owned(),
        )
    })
}

fn clean_optional_idempotency(raw: Option<String>) -> Result<Option<String>, (StatusCode, String)> {
    let Some(s) = raw else {
        return Ok(None);
    };
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.len() > 128 || trimmed.chars().any(char::is_control) {
        return Err((
            StatusCode::BAD_REQUEST,
            "idempotency key must be 1..=128 printable characters".to_owned(),
        ));
    }
    Ok(Some(trimmed.to_owned()))
}

fn slugify_device(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut last_dash = false;
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "device".to_owned()
    } else {
        out
    }
}

fn short_id(id: ItemId) -> String {
    let full = id.to_string();
    full.chars().take(SHORT_ID_DIGITS).collect()
}

const fn presence_label(presence: ItemPresence) -> &'static str {
    match presence {
        ItemPresence::Here => "here",
        ItemPresence::Remote { .. } => "remote",
    }
}

fn phone_read_policy(store: &ShelfStore) -> Result<AgentPolicy, shelf_store::StoreError> {
    let existing = store.load_agent_policy()?;
    Ok(AgentPolicy {
        allow_read: true,
        allow_put: false,
        allow_live_clipboard_write: false,
        blocked_bundles: existing.blocked_bundles,
        max_inline_bytes: ITEM_INLINE_TEXT_BYTES,
    })
}

fn load_phone_visible_item(
    store: &ShelfStore,
    id: ItemId,
) -> Result<Option<ClipItem>, shelf_store::StoreError> {
    let policy = phone_read_policy(store)?;
    let Some(item) = store.get_item(id)? else {
        return Ok(None);
    };
    if item.deleted_at_ms.is_some()
        || !policy.can_read_item(
            item.is_local_only,
            item.source_app.as_ref().map(|a| a.bundle_id.as_str()),
        )
    {
        return Ok(None);
    }
    Ok(Some(item))
}

fn item_thumb_hash(item: &ClipItem) -> Option<shelf_protocol::ContentHash> {
    match &item.details {
        ItemDetails::Image(meta) => meta.thumb_hash,
        ItemDetails::File(meta) => meta.thumb_hash,
        _ => None,
    }
}

fn primary_representation(item: &ClipItem) -> Option<&shelf_protocol::RepresentationMeta> {
    if item.kind == ContentKind::Image {
        item.representations
            .iter()
            .find(|r| r.mime.starts_with("image/"))
            .or_else(|| item.representations.first())
    } else {
        plain_text_of(item.representations.iter().filter(|r| r.uti != FILE_URL))
            .or_else(|| item.representations.iter().find(|r| is_plain_text(&r.uti)))
            .or_else(|| item.representations.first())
    }
}

fn read_item_plain_text(
    store: &ShelfStore,
    item: &ClipItem,
    max_bytes: usize,
) -> Result<Option<(String, bool)>, shelf_store::StoreError> {
    if matches!(item.kind, ContentKind::Image | ContentKind::File) {
        return Ok(None);
    }
    let Some(rep) = plain_text_of(item.representations.iter().filter(|r| r.uti != FILE_URL)) else {
        return Ok(None);
    };
    let is_utf16 = matches!(
        rep.uti.as_str(),
        "public.utf16-plain-text" | "public.utf16-external-plain-text"
    );
    // Allow 2x raw read cap for UTF-16 so `max_bytes` of UTF-8 still fits cleanly.
    let read_cap = if is_utf16 {
        max_bytes.saturating_mul(2)
    } else {
        max_bytes
    };
    let Some((mut bytes, mut truncated)) =
        store.content_prefix(item.id, rep.blob_hash, read_cap)?
    else {
        return Ok(None);
    };
    let mut text = if is_utf16 {
        if truncated && bytes.len() % 2 == 1 {
            bytes.pop();
        }
        decode_text(&rep.uti, &bytes)
    } else if truncated {
        // Trim any incomplete trailing UTF-8 sequence caused by byte-level prefix cutoff.
        match std::str::from_utf8(&bytes) {
            Ok(valid) => valid.to_owned(),
            Err(err) if err.error_len().is_none() => {
                String::from_utf8(bytes[..err.valid_up_to()].to_vec()).unwrap_or_default()
            }
            Err(_) => return Ok(None),
        }
    } else {
        let Ok(s) = String::from_utf8(bytes) else {
            return Ok(None);
        };
        s
    };
    if text.len() > max_bytes {
        let mut end = max_bytes;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        truncated = true;
    }
    Ok(Some((text, truncated)))
}

#[derive(Debug, Serialize)]
struct InboxItemView {
    id: String,
    short_id: String,
    kind: ContentKind,
    created_at_ms: u64,
    updated_at_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    preview_text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_app: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    site: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_url: Option<String>,
    is_saved: bool,
    has_thumbnail: bool,
    presence: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    mime: Option<String>,
    byte_size: u64,
}

fn build_item_view(
    store: &ShelfStore,
    item: &ClipItem,
    inline_text_cap: Option<usize>,
    include_source_url: bool,
) -> Result<Box<InboxItemView>, shelf_store::StoreError> {
    let presence = presence_label(store.item_presence(item));
    let (text, truncated) = match inline_text_cap {
        Some(cap) => match read_item_plain_text(store, item, cap)? {
            Some((s, trunc)) => (Some(s), trunc),
            None => (None, false),
        },
        None => (None, false),
    };
    let has_thumbnail = item_thumb_hash(item).is_some_and(|h| store.blobs().has_thumb(h));
    let primary = primary_representation(item);
    Ok(Box::new(InboxItemView {
        id: item.id.to_string(),
        short_id: short_id(item.id),
        kind: item.kind,
        created_at_ms: item.created_at_ms,
        updated_at_ms: item.updated_at_ms,
        title: item.title.clone(),
        preview_text: item.preview_text.clone(),
        text,
        truncated,
        source_app: item.source_app.as_ref().map(|a| a.name.clone()),
        site: item
            .source_url
            .as_deref()
            .and_then(Page::parse)
            .map(|page| page.site().to_owned()),
        source_url: include_source_url
            .then(|| item.source_url.clone())
            .flatten(),
        is_saved: item.is_saved,
        has_thumbnail,
        presence,
        mime: primary.map(|r| r.mime.clone()),
        byte_size: primary.map_or(0, |r| r.byte_size),
    }))
}

fn safe_download_mime(mime: &str) -> (&'static str, &'static str, bool) {
    match mime.trim().to_ascii_lowercase().as_str() {
        "image/png" => ("image/png", "png", false),
        "image/jpeg" => ("image/jpeg", "jpg", false),
        "image/webp" => ("image/webp", "webp", false),
        "image/gif" => ("image/gif", "gif", false),
        "text/plain" | "text/plain;charset=utf-8" | "text/plain; charset=utf-8" => {
            ("text/plain; charset=utf-8", "txt", false)
        }
        _ => ("application/octet-stream", "bin", true),
    }
}

fn extract_bearer(header: Option<&HeaderValue>) -> Option<String> {
    let raw = header?.to_str().ok()?.trim();
    let (scheme, value) = raw.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn parse_query_params(raw: &str) -> Result<HashMap<String, String>, String> {
    let mut out = HashMap::new();
    if raw.is_empty() {
        return Ok(out);
    }
    for pair in raw.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let key = percent_decode(k)?;
        let val = percent_decode(v)?;
        out.insert(key, val);
    }
    Ok(out)
}

fn percent_decode(input: &str) -> Result<String, String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' => {
                if i + 2 >= bytes.len() {
                    return Err("malformed percent-encoding in query string".to_owned());
                }
                let hi = hex_val(bytes[i + 1])
                    .ok_or_else(|| "malformed hex digit in query string".to_owned())?;
                let lo = hex_val(bytes[i + 2])
                    .ok_or_else(|| "malformed hex digit in query string".to_owned())?;
                out.push((hi << 4) | lo);
                i += 3;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| "query string is not valid UTF-8".to_owned())
}

const fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn apply_security_headers(headers: &mut http::HeaderMap, is_html: bool) {
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    headers.insert(
        CACHE_CONTROL,
        HeaderValue::from_static(if is_html { "no-cache" } else { "no-store" }),
    );
    if is_html {
        headers.insert(
            CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(STRICT_HTML_CSP),
        );
    }
}

fn static_response(
    bytes: &'static [u8],
    content_type: &'static str,
    is_html: bool,
) -> Response<Full<Bytes>> {
    let mut resp = Response::new(Full::new(Bytes::from_static(bytes)));
    *resp.status_mut() = StatusCode::OK;
    apply_security_headers(resp.headers_mut(), is_html);
    if !is_html {
        resp.headers_mut()
            .insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    }
    resp.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    resp
}

fn json_response(
    status: StatusCode,
    payload: &Value,
    extra: &[(HeaderName, HeaderValue)],
) -> Response<Full<Bytes>> {
    let bytes = serde_json::to_vec(payload).unwrap_or_else(|_| b"{}".to_vec());
    let mut resp = Response::new(Full::new(Bytes::from(bytes)));
    *resp.status_mut() = status;
    apply_security_headers(resp.headers_mut(), false);
    resp.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    for (k, v) in extra {
        resp.headers_mut().insert(k.clone(), v.clone());
    }
    resp
}

fn empty_no_content(
    kind: Option<ContentKind>,
    presence: Option<&'static str>,
) -> Response<Full<Bytes>> {
    let mut resp = Response::new(Full::new(Bytes::new()));
    *resp.status_mut() = StatusCode::NO_CONTENT;
    apply_security_headers(resp.headers_mut(), false);
    if let Some(k) = kind {
        resp.headers_mut().insert(
            HeaderName::from_static("x-shelf-kind"),
            HeaderValue::from_static(k.as_str()),
        );
    }
    if let Some(p) = presence {
        resp.headers_mut().insert(
            HeaderName::from_static("x-shelf-presence"),
            HeaderValue::from_static(p),
        );
    }
    resp
}

fn unauthorized(msg: &str) -> Response<Full<Bytes>> {
    json_response(
        StatusCode::UNAUTHORIZED,
        &json!({ "error": "unauthorized", "message": msg }),
        &[(
            WWW_AUTHENTICATE,
            HeaderValue::from_static("Bearer realm=\"shelf-inbox\""),
        )],
    )
}

fn forbidden(token: &InboxTokenRecord, msg: &str) -> Response<Full<Bytes>> {
    json_response(
        StatusCode::FORBIDDEN,
        &json!({
            "error": "forbidden",
            "message": msg,
            "device": token.name,
            "scope": token.scope,
        }),
        &[],
    )
}

fn bad_request(msg: &str) -> Response<Full<Bytes>> {
    json_response(
        StatusCode::BAD_REQUEST,
        &json!({ "error": "bad_request", "message": msg }),
        &[],
    )
}

fn not_found_json(msg: &str) -> Response<Full<Bytes>> {
    json_response(
        StatusCode::NOT_FOUND,
        &json!({ "error": "not_found", "message": msg }),
        &[],
    )
}

fn internal_error(context: &str, err: &dyn std::fmt::Display) -> Response<Full<Bytes>> {
    eprintln!("shelf inbox: {context} failed: {err}");
    json_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        &json!({ "error": "internal_error", "message": "internal server error" }),
        &[],
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use shelf_core::FakeClock;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    async fn spawn_test_server(
        dir: &Path,
        clock: Arc<FakeClock>,
    ) -> (SocketAddr, watch::Sender<bool>, tokio::task::JoinHandle<()>) {
        let store =
            ShelfStore::open(&StoreConfig::new(dir.to_path_buf()), DeviceId::new("box")).unwrap();
        let state = Arc::new(InboxState::new(
            store,
            dir.to_path_buf(),
            DeviceId::new("box"),
            clock,
        ));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = watch::channel(false);
        let handle = tokio::spawn(serve_inbox(listener, state, rx));
        (addr, tx, handle)
    }

    async fn http_call(
        addr: SocketAddr,
        method: &str,
        path: &str,
        token: Option<&str>,
        content_type: Option<&str>,
        extra_headers: &[(&str, &str)],
        body: &[u8],
    ) -> (u16, HashMap<String, String>, Vec<u8>) {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let mut req =
            format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n");
        if let Some(tok) = token {
            req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
        }
        if let Some(ct) = content_type {
            req.push_str(&format!("Content-Type: {ct}\r\n"));
        }
        for (k, v) in extra_headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        if !body.is_empty() || method == "POST" {
            req.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }
        req.push_str("\r\n");
        stream.write_all(req.as_bytes()).await.unwrap();
        if !body.is_empty() {
            stream.write_all(body).await.unwrap();
        }
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.unwrap();
        let split = buf
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("valid HTTP response");
        let head = std::str::from_utf8(&buf[..split]).unwrap();
        let resp_body = buf[split + 4..].to_vec();
        let mut lines = head.lines();
        let status_line = lines.next().unwrap();
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        let mut headers = HashMap::new();
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
            }
        }
        (status, headers, resp_body)
    }

    fn tiny_png() -> Vec<u8> {
        // Minimal valid 1x1 blue RGBA PNG (70 bytes, verified CRC).
        vec![
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9C, 0x63, 0x10, 0xA9, 0xB8, 0xF3, 0x1F, 0x00, 0x04, 0x74, 0x02, 0x68, 0x62, 0x8A,
            0xEA, 0xC3, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ]
    }

    #[tokio::test]
    async fn inbox_full_lifecycle_auth_scopes_revocation_and_privacy() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(FakeClock::new(1_766_700_000_000));
        let mut admin_store = ShelfStore::open(
            &StoreConfig::new(dir.path().to_path_buf()),
            DeviceId::new("box"),
        )
        .unwrap();

        let rw = admin_store
            .create_inbox_token("Motorola Edge", InboxTokenScope::ReadWrite, clock.as_ref())
            .unwrap();
        let ro = admin_store
            .create_inbox_token("Read Phone", InboxTokenScope::ReadOnly, clock.as_ref())
            .unwrap();
        let wo = admin_store
            .create_inbox_token("Drop Box", InboxTokenScope::WriteOnly, clock.as_ref())
            .unwrap();

        // Block one bundle and seed both a local-only clip and a blocked-bundle clip.
        let mut policy = admin_store.load_agent_policy().unwrap();
        policy.blocked_bundles.insert("com.secret.vault".to_owned());
        admin_store.save_agent_policy(&policy).unwrap();

        let local_secret = "local-only-secret-do-not-expose";
        let local_res = ingest_clipboard_items_with_provenance(
            &mut admin_store,
            &[vec![RawRepresentation {
                uti: PLAIN_TEXT.to_owned(),
                bytes: local_secret.as_bytes().to_vec(),
            }]],
            None,
            &PrivacyPolicy::default(),
            &DeviceId::new("box"),
            clock.as_ref(),
            &IngestMeta {
                options: &IngestOptions {
                    force_local_only: true,
                    bypass_privacy_policy: true,
                    ..Default::default()
                },
                actor: None,
                provenance: None,
            },
        )
        .unwrap();
        let IngestOutcome::Stored {
            item: local_item, ..
        } = local_res
        else {
            panic!("expected local item stored");
        };

        let blocked_source = IngestSourceApp {
            bundle_id: "com.secret.vault".to_owned(),
            name: "SecretVaultApp".to_owned(),
            accent_argb: None,
            icon_png: None,
        };
        ingest_clipboard_items_with_provenance(
            &mut admin_store,
            &[vec![RawRepresentation {
                uti: PLAIN_TEXT.to_owned(),
                bytes: b"shared-text-inside-blocked-app".to_vec(),
            }]],
            Some(&blocked_source),
            &PrivacyPolicy::default(),
            &DeviceId::new("box"),
            clock.as_ref(),
            &IngestMeta {
                options: &IngestOptions {
                    title_override: Some("VaultSecretTitle".to_owned()),
                    bypass_privacy_policy: true,
                    ..Default::default()
                },
                actor: None,
                provenance: None,
            },
        )
        .unwrap();

        let (addr, shutdown_tx, handle) = spawn_test_server(dir.path(), Arc::clone(&clock)).await;

        // 1. Public shell + CSP + health work without auth, with zero clip leak.
        let (st, hdrs, html) = http_call(addr, "GET", "/", None, None, &[], b"").await;
        assert_eq!(st, 200);
        assert!(hdrs["content-security-policy"].contains("script-src 'self'"));
        assert!(!hdrs["content-security-policy"].contains("unsafe-inline"));
        assert!(!String::from_utf8_lossy(&html).contains(local_secret));

        let (st, _, _) = http_call(addr, "GET", "/health", None, None, &[], b"").await;
        assert_eq!(st, 200);

        // 2. Unauthenticated & wrong-token requests get 401.
        let (st, hdrs, _) = http_call(addr, "GET", "/now", None, None, &[], b"").await;
        assert_eq!(st, 401);
        assert!(hdrs.contains_key("www-authenticate"));
        let (st, _, _) = http_call(addr, "GET", "/now", Some("shf_invalid"), None, &[], b"").await;
        assert_eq!(st, 401);

        // 3. Local-only & blocked-bundle clips are invisible to /now, /search, and /item/:id.
        let (st, _, body) = http_call(addr, "GET", "/now", Some(&rw.token), None, &[], b"").await;
        assert_eq!(st, 200);
        let now_json: Value = serde_json::from_slice(&body).unwrap();
        assert!(now_json["item"].is_null());

        let (st, _, _) = http_call(
            addr,
            "GET",
            &format!("/item/{}", local_item.id),
            Some(&rw.token),
            None,
            &[],
            b"",
        )
        .await;
        assert_eq!(st, 404);

        // 4. Posting text matching a blocked-bundle clip must NEVER leak its source_app or title.
        let (st, _, blocked_post) = http_call(
            addr,
            "POST",
            "/clip",
            Some(&rw.token),
            Some("text/plain"),
            &[],
            b"shared-text-inside-blocked-app",
        )
        .await;
        assert_eq!(st, 201);
        let blocked_str = String::from_utf8_lossy(&blocked_post);
        assert!(!blocked_str.contains("SecretVaultApp"));
        assert!(!blocked_str.contains("VaultSecretTitle"));

        // 5. DELETE is unconditionally refused with 405.
        let (st, _, _) = http_call(
            addr,
            "DELETE",
            &format!("/item/{}", local_item.id),
            Some(&rw.token),
            None,
            &[],
            b"",
        )
        .await;
        assert_eq!(st, 405);

        // 6. Scope enforcement: read-only cannot POST; write-only cannot GET /now or /search.
        let (st, _, _) = http_call(
            addr,
            "POST",
            "/clip",
            Some(&ro.token),
            Some("text/plain"),
            &[],
            b"blocked write",
        )
        .await;
        assert_eq!(st, 403);
        let (st, _, _) = http_call(addr, "GET", "/now", Some(&wo.token), None, &[], b"").await;
        assert_eq!(st, 403);
        let (st, _, _) = http_call(
            addr,
            "GET",
            "/search?q=test",
            Some(&wo.token),
            None,
            &[],
            b"",
        )
        .await;
        assert_eq!(st, 403);

        // 7. POST /clip text/plain + idempotency + conflict (409) + GET /now (JSON & plain text).
        clock.advance(1_000);
        let (st, _, body) = http_call(
            addr,
            "POST",
            "/clip",
            Some(&rw.token),
            Some("text/plain; charset=utf-8"),
            &[
                ("X-Shelf-Title", "Phone note"),
                ("X-Shelf-Idempotency-Key", "req-001"),
            ],
            b"hello from motorola edge",
        )
        .await;
        assert_eq!(st, 201);
        let posted: Value = serde_json::from_slice(&body).unwrap();
        let posted_id = posted["item"]["id"].as_str().unwrap().to_owned();
        assert_eq!(posted["item"]["source_app"], "Motorola Edge");
        assert_eq!(posted["item"]["text"], "hello from motorola edge");
        assert_eq!(posted["deduplicated"], false);

        // Retry with same idempotency key and identical payload returns 200 and same item ID.
        let (st, _, body2) = http_call(
            addr,
            "POST",
            "/clip",
            Some(&rw.token),
            Some("text/plain"),
            &[
                ("X-Shelf-Title", "Phone note"),
                ("X-Shelf-Idempotency-Key", "req-001"),
            ],
            b"hello from motorola edge",
        )
        .await;
        assert_eq!(st, 200);
        let posted2: Value = serde_json::from_slice(&body2).unwrap();
        assert_eq!(posted2["item"]["id"], posted_id);
        assert_eq!(posted2["deduplicated"], true);

        // Reusing the same idempotency key with a DIFFERENT payload returns 409 Conflict.
        let (st, _, _) = http_call(
            addr,
            "POST",
            "/clip",
            Some(&rw.token),
            Some("text/plain"),
            &[("X-Shelf-Idempotency-Key", "req-001")],
            b"different payload under same key",
        )
        .await;
        assert_eq!(st, 409);

        // Write-only token posting duplicate text gets 201 minimal receipt without leaking desktop metadata.
        let (st, _, wo_dup) = http_call(
            addr,
            "POST",
            "/clip",
            Some(&wo.token),
            Some("text/plain"),
            &[],
            b"hello from motorola edge",
        )
        .await;
        assert_eq!(st, 201);
        let wo_json: Value = serde_json::from_slice(&wo_dup).unwrap();
        assert_eq!(wo_json["stored"], true);
        assert!(wo_json.get("deduplicated").is_none());
        assert!(wo_json["item"].get("source_app").is_none());
        assert!(wo_json["item"].get("title").is_none());

        // Explicit ?format=json overrides Accept: text/plain.
        let (st, hdrs, _) = http_call(
            addr,
            "GET",
            "/now?format=json",
            Some(&ro.token),
            None,
            &[("Accept", "text/plain")],
            b"",
        )
        .await;
        assert_eq!(st, 200);
        assert!(hdrs["content-type"].starts_with("application/json"));

        let (st, _, plain_body) = http_call(
            addr,
            "GET",
            "/now?format=text",
            Some(&ro.token),
            None,
            &[],
            b"",
        )
        .await;
        assert_eq!(st, 200);
        assert_eq!(plain_body, b"hello from motorola edge");

        let (st, _, search_body) = http_call(
            addr,
            "GET",
            "/search?q=motorola&limit=10",
            Some(&ro.token),
            None,
            &[],
            b"",
        )
        .await;
        assert_eq!(st, 200);
        let search_json: Value = serde_json::from_slice(&search_body).unwrap();
        assert_eq!(search_json["count"], 1);
        assert_eq!(search_json["items"][0]["id"], posted_id);

        // 8. Base64 text/plain enforces 1 MiB cap and valid UTF-8.
        let bad_utf8_b64 = BASE64_STANDARD.encode([0xFF, 0xFE, 0xFD]);
        let (st, _, _) = http_call(
            addr,
            "POST",
            "/clip",
            Some(&rw.token),
            Some("application/json"),
            &[],
            json!({ "base64": bad_utf8_b64, "mime": "text/plain" })
                .to_string()
                .as_bytes(),
        )
        .await;
        assert_eq!(st, 400);

        let huge_text_b64 = BASE64_STANDARD.encode(vec![b'x'; MAX_TEXT_BODY_BYTES + 16]);
        let (st, _, _) = http_call(
            addr,
            "POST",
            "/clip",
            Some(&rw.token),
            Some("application/json"),
            &[],
            json!({ "base64": huge_text_b64, "mime": "text/plain" })
                .to_string()
                .as_bytes(),
        )
        .await;
        assert_eq!(st, 413);

        // 9. POST /clip image/png generates thumbnail + serves /thumb and /raw; rejects spoofed bytes.
        let (st, _, _) = http_call(
            addr,
            "POST",
            "/clip",
            Some(&wo.token),
            Some("image/png"),
            &[],
            b"not really a png",
        )
        .await;
        assert_eq!(st, 400);

        clock.advance(1_000);
        let png = tiny_png();
        let (st, _, img_body) = http_call(
            addr,
            "POST",
            "/clip",
            Some(&wo.token),
            Some("image/png"),
            &[("X-Shelf-Title", "Whiteboard")],
            &png,
        )
        .await;
        assert_eq!(st, 201);
        let img_json: Value = serde_json::from_slice(&img_body).unwrap();
        let img_id = img_json["item"]["id"].as_str().unwrap();
        assert_eq!(img_json["item"]["kind"], "image");

        // GET /now?format=text on an image returns 204 (never substitutes caption text!).
        let (st, hdrs, empty) = http_call(
            addr,
            "GET",
            "/now?format=text",
            Some(&rw.token),
            None,
            &[],
            b"",
        )
        .await;
        assert_eq!(st, 204);
        assert!(empty.is_empty());
        assert_eq!(hdrs["x-shelf-kind"], "image");

        let (st, hdrs, thumb) = http_call(
            addr,
            "GET",
            &format!("/item/{img_id}/thumb"),
            Some(&rw.token),
            None,
            &[],
            b"",
        )
        .await;
        assert_eq!(st, 200);
        assert_eq!(hdrs["content-type"], "image/webp");
        assert!(thumb.starts_with(b"RIFF"));

        let (st, hdrs, raw) = http_call(
            addr,
            "GET",
            &format!("/item/{img_id}/raw"),
            Some(&rw.token),
            None,
            &[],
            b"",
        )
        .await;
        assert_eq!(st, 200);
        assert_eq!(hdrs["content-type"], "image/png");
        assert_eq!(raw, png);

        // 10. Oversized text/plain body is rejected with 413 Payload Too Large.
        let huge = vec![b'a'; MAX_TEXT_BODY_BYTES + 16];
        let (st, _, _) = http_call(
            addr,
            "POST",
            "/clip",
            Some(&rw.token),
            Some("text/plain"),
            &[],
            &huge,
        )
        .await;
        assert_eq!(st, 413);

        // 11. Cross-connection revocation takes effect on the very next HTTP request.
        let revoked = admin_store
            .revoke_inbox_token(&rw.record.id, clock.as_ref())
            .unwrap();
        assert!(matches!(revoked, RevokeInboxOutcome::Revoked(_)));
        let (st, _, _) = http_call(addr, "GET", "/now", Some(&rw.token), None, &[], b"").await;
        assert_eq!(st, 401);

        // 12. CLI token commands accept --json cleanly.
        let list_out = run_inbox_command(
            &mut admin_store,
            &["token".to_owned(), "list".to_owned(), "--json".to_owned()],
        )
        .unwrap();
        assert_eq!(list_out["count"], 2);

        shutdown_tx.send_replace(true);
        handle.await.unwrap();
    }

    #[test]
    fn non_loopback_bind_refuses_without_explicit_insecure_flag() {
        let dir = tempfile::tempdir().unwrap();
        let err = run_serve(
            dir.path(),
            &DeviceId::new("box"),
            &["--bind".to_owned(), "0.0.0.0:47832".to_owned()],
        )
        .unwrap_err();
        assert_eq!(err.code, WireErrorCode::PolicyDenied);
    }
}
