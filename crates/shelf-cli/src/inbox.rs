//! F7 Stage 2 phone inbox HTTP server (`shelf inbox`), fine-grained device tokens, privacy-safe
//! audit logs, target-owned handoff offers, hybrid/meaning search, and metadata-only SSE push.
//!
//! Binds strictly to loopback by default (`127.0.0.1:47832`) for use behind `tailscale serve`
//! HTTPS on the always-on Linux box (or `adb reverse` for local Android testing). Phone tokens
//! are scoped with explicit capabilities and default to a 24-hour window on unsaved clips unless
//! `archive:read` is granted. They can never delete clips, alter settings, or write the host's
//! live clipboard directly.

use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use http::header::{
    ACCEPT, ALLOW, AUTHORIZATION, CACHE_CONTROL, CONNECTION, CONTENT_DISPOSITION,
    CONTENT_SECURITY_POLICY, CONTENT_TYPE, HeaderName, HeaderValue, REFERRER_POLICY, RETRY_AFTER,
    WWW_AUTHENTICATE, X_CONTENT_TYPE_OPTIONS, X_FRAME_OPTIONS,
};
use http::{Method, Request, Response, StatusCode};
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::body::{Body, Bytes, Frame, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use shelf_core::{
    AgentPolicy, Clock, Page, ParsedQuery, PrivacyPolicy, SystemClock, WireErrorCode, hash_bytes,
};
use shelf_platform::FakePlatform;
use shelf_protocol::formats::{SOURCE_URL_UTI, mime_to_uti};
use shelf_protocol::{
    ActorAttestation, ActorKind, ActorMeta, ClipEvent, ClipEventKind, ClipItem, ContentKind,
    DeviceId, HANDFUL_UTI, HandfulManifest, HandfulMember, HandfulPlainSummary, ItemDetails,
    ItemId, ItemPresence, MAX_HANDFUL_MEMBERS, render_handful_plain_text, validate_handful_role,
};
use shelf_store::{
    DEFAULT_MEANING_MIN_SCORE, DurableEvent, EVENT_KIND_BEFORE_IMAGE, EVENT_KIND_ERASED,
    EVENT_KIND_HANDOFF, EVENT_KIND_PASTED, EVENT_KIND_SEARCH_MISS, InboxAuditEntry,
    InboxCapability, InboxIdempotencyLookup, InboxTokenRecord, InboxTokenScope, IngestMeta,
    IngestOptions, IngestOutcome, IngestSourceApp, RawRepresentation, RevokeInboxOutcome,
    SearchCursor, ShelfStore, StoreConfig, VectorIndex, ingest::decode_text,
    ingest_clipboard_items_with_provenance, validate_token_name,
};
use tokio::net::TcpListener;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, broadcast, mpsc, watch};
use tokio::time::timeout;
use url::Url;

use crate::content::{FILE_URL, PLAIN_TEXT, is_plain_text, plain_text_of};
use crate::ipc::{
    ShelfNotifyEvent, SubscribeOutcome, SubscribeRequest, notify_listener,
    subscribe_events_cancellable,
};
use crate::meaning::{
    MeaningStatus, fetch_query_embedding, free_text_query, rank_meaning_hits_with_policy,
    resolve_sense_socket, should_auto_spawn_sense,
};
use crate::ops::{CmdError, SHORT_ID_DIGITS, ShelfOps};

/// Default loopback bind address (`shelf-sync` uses `47831`; inbox uses `47832`).
pub const DEFAULT_INBOX_PORT: u16 = 47832;
/// Hard cap on concurrent non-SSE HTTP connections accepted by `shelf inbox serve`.
const MAX_CONCURRENT_CONNS: usize = 32;
/// Dedicated cap on concurrent long-lived SSE `GET /events` streams.
const MAX_SSE_CONNS: usize = 8;
/// Hard cap on simultaneous `POST /clip` uploads being buffered in RAM.
const MAX_CONCURRENT_UPLOADS: usize = 4;
/// Maximum time allowed to receive HTTP request headers on a connection.
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum time allowed to stream a request body.
const BODY_READ_TIMEOUT: Duration = Duration::from_secs(30);
/// Hard lifetime ceiling for one non-SSE HTTP connection so stalled TCP readers release permits.
const CONNECTION_MAX_LIFETIME: Duration = Duration::from_secs(120);
/// Maximum HTTP header block size (`16 KiB`).
const MAX_HEADER_BYTES: usize = 16 * 1024;
/// Maximum per-connection HTTP read buffer size (`32 KiB`).
const MAX_CONN_BUF_BYTES: usize = 32 * 1024;
/// Maximum raw UTF-8 text payload accepted by `POST /clip` (`text/plain`).
const MAX_TEXT_BODY_BYTES: usize = 1024 * 1024;
/// Maximum raw binary/image payload accepted by `POST /clip` (`16 MiB`).
const MAX_MEDIA_BODY_BYTES: usize = 16 * 1024 * 1024;
/// Maximum `multipart/form-data` payload size (`16 MiB` image + `256 KiB` form framing/fields).
const MAX_MULTIPART_BODY_BYTES: usize = MAX_MEDIA_BODY_BYTES + 256 * 1024;
/// Maximum size for any single non-file `multipart/form-data` text field (`64 KiB`).
const MAX_MULTIPART_FIELD_BYTES: usize = 64 * 1024;
/// Maximum number of parts allowed in a single `multipart/form-data` body.
const MAX_MULTIPART_PARTS: usize = 16;
/// Maximum JSON request body size (large enough for a 16 MiB base64 payload + fields).
const MAX_JSON_BODY_BYTES: usize = 24 * 1024 * 1024;
/// Maximum items accepted in a single JSON batch `POST /clip` request.
const MAX_BATCH_ITEMS: usize = 12;
/// Maximum persisted Handful manifest JSON bytes read when expanding `GET /item/:id`.
const MAX_HANDFUL_MANIFEST_BYTES: usize = 64 * 1024;
/// Maximum JSON body size for lightweight control endpoints (`POST /trigger`, `POST /handoff`).
const MAX_CONTROL_BODY_BYTES: usize = 16 * 1024;
/// Maximum inline UTF-8 text bytes returned in `GET /now`.
const NOW_INLINE_TEXT_BYTES: usize = 64 * 1024;
/// Maximum inline UTF-8 text bytes returned in `GET /item/:id` and `GET /now?format=text`.
const ITEM_INLINE_TEXT_BYTES: usize = 1024 * 1024;
/// Minimum interval between updating `last_used_at_ms` on an inbox token (`60 s`).
const TOUCH_INTERVAL_MS: u64 = 60_000;
/// Lean SQLite page cache for the long-lived inbox server (matches `SyncNode`).
const INBOX_SQLITE_CACHE_KIB: u32 = 512;
/// Maximum search results returned per page.
const MAX_SEARCH_LIMIT: usize = 50;
/// Default search results returned per page.
const DEFAULT_SEARCH_LIMIT: usize = 25;
/// Maximum audit rows returned by `shelf inbox audit`.
const MAX_AUDIT_LIMIT: usize = 2_000;
/// Default audit rows returned by `shelf inbox audit`.
const DEFAULT_AUDIT_LIMIT: usize = 50;
/// Maximum accepted title length on `POST /clip`.
const MAX_TITLE_CHARS: usize = 200;
/// Maximum accepted source URL length on `POST /clip`.
const MAX_URL_BYTES: usize = 2048;
/// Maximum accepted `detail` character length on `POST /trigger`.
const MAX_TRIGGER_DETAIL_CHARS: usize = 512;
/// General per-token rate limit: `120` requests per `60 s` (burst `40`).
const GENERAL_RATE_PER_MIN: f64 = 120.0;
const GENERAL_RATE_BURST: f64 = 40.0;
/// Stricter per-token rate limit for `POST /trigger`: `10` requests per `60 s` (burst `5`).
const TRIGGER_RATE_PER_MIN: f64 = 10.0;
const TRIGGER_RATE_BURST: f64 = 5.0;
/// Maximum tracked per-token rate-limit buckets before evicting stale entries.
const MAX_RATE_BUCKETS: usize = 256;
/// Cached `VectorIndex` idle lifetime before eviction and OS heap trim (`60 s`).
const VECTOR_IDLE_EVICT_MS: u64 = 60_000;
/// Interval at which the background idle reaper checks `VectorIndex` staleness (`30 s`).
const VECTOR_REAPER_INTERVAL: Duration = Duration::from_secs(30);
/// SQLite `events_after` fallback poll interval for headless SSE streams (`500 ms`).
const SSE_POLL_INTERVAL: Duration = Duration::from_millis(500);
/// SSE heartbeat comment and token-revocation re-check interval (`25 s`).
const SSE_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(25);
/// Maximum events fetched per SSE poll batch.
const SSE_BATCH_LIMIT: usize = 64;
/// Bounded per-SSE outbound frame queue capacity.
const SSE_CHANNEL_CAPACITY: usize = 64;
/// Bounded timeout for delivering a single frame to an SSE client channel.
const SSE_SEND_TIMEOUT: Duration = Duration::from_secs(5);
/// Bounded timeout for sending best-effort desktop notifications over `shelf.sock`.
const NOTIFY_LISTENER_TIMEOUT: Duration = Duration::from_secs(2);
/// Maximum prefix bytes scanned for a multipart part's header/body separator (`8 KiB`).
const MAX_MULTIPART_HEADER_BYTES: usize = 8 * 1024;

/// Allowlisted neutral trigger actions accepted by `POST /trigger`.
const ALLOWED_TRIGGER_ACTIONS: &[&str] = &[
    "ask_agent",
    "summarise",
    "translate",
    "explain",
    "extract",
    "quick_action",
    "handful_ready",
];

const UI_HTML: &str = include_str!("inbox_ui.html");
const UI_CSS: &str = include_str!("inbox_ui.css");
const UI_JS: &str = include_str!("inbox_ui.js");
const UI_SW_JS: &str = include_str!("inbox_sw.js");
const UI_MANIFEST: &str = include_str!("inbox_manifest.json");
const UI_ICON_SVG: &str = include_str!("inbox_icon.svg");

const STRICT_HTML_CSP: &str = "default-src 'none'; script-src 'self'; worker-src 'self'; style-src 'self'; img-src 'self' blob:; connect-src 'self'; manifest-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'";

type InboxBody = BoxBody<Bytes, Infallible>;

fn full_body(bytes: impl Into<Bytes>) -> InboxBody {
    Full::new(bytes.into()).boxed()
}

/// Zero-dependency streaming HTTP body backed by a bounded `tokio::sync::mpsc::Receiver<Bytes>`.
struct SseBody(mpsc::Receiver<Bytes>);

impl Body for SseBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        self.0
            .poll_recv(cx)
            .map(|opt| opt.map(|chunk| Ok(Frame::data(chunk))))
    }
}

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

/// Runs `shelf inbox <token|audit|handoff>` commands against an opened store.
pub fn run_inbox_command(store: &mut ShelfStore, args: &[String]) -> Result<Value, CmdError> {
    let Some(subcmd) = args.first().map(String::as_str) else {
        return Err(usage_error());
    };
    let rest = &args[1..];
    match subcmd {
        "token" => run_token_command(store, rest),
        "audit" => run_audit_command(store, rest),
        "handoff" => run_handoff_command(store, rest),
        other => Err(CmdError::new(
            WireErrorCode::InvalidArgument,
            format!(
                "unknown inbox subcommand {other:?}; expected `serve`, `token`, `audit`, or `handoff`"
            ),
        )),
    }
}

fn usage_error() -> CmdError {
    CmdError::new(
        WireErrorCode::InvalidArgument,
        "usage: shelf inbox <serve [--bind ADDR] [--allow-insecure-http] [--duration-secs N] | token <create|list|revoke> | audit [--token ID] [--limit N] | handoff [list [--to DEVICE] [--all]]>",
    )
}

fn run_audit_command(store: &ShelfStore, args: &[String]) -> Result<Value, CmdError> {
    let mut token_id: Option<String> = None;
    let mut limit = DEFAULT_AUDIT_LIMIT;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => {}
            "--token" => {
                i += 1;
                let val = args.get(i).ok_or_else(|| {
                    CmdError::new(
                        WireErrorCode::InvalidArgument,
                        "--token requires a token ID",
                    )
                })?;
                token_id = Some(val.clone());
            }
            "--limit" => {
                i += 1;
                let raw = args.get(i).ok_or_else(|| {
                    CmdError::new(
                        WireErrorCode::InvalidArgument,
                        "--limit requires an integer",
                    )
                })?;
                let parsed = raw.parse::<usize>().map_err(|_| {
                    CmdError::new(
                        WireErrorCode::InvalidArgument,
                        format!("invalid --limit: {raw}"),
                    )
                })?;
                if !(1..=MAX_AUDIT_LIMIT).contains(&parsed) {
                    return Err(CmdError::new(
                        WireErrorCode::InvalidArgument,
                        format!("--limit must be between 1 and {MAX_AUDIT_LIMIT}"),
                    ));
                }
                limit = parsed;
            }
            other => {
                return Err(CmdError::new(
                    WireErrorCode::InvalidArgument,
                    format!("unknown flag for `shelf inbox audit`: {other}"),
                ));
            }
        }
        i += 1;
    }
    let entries: Vec<InboxAuditEntry> = store.list_inbox_audit(token_id.as_deref(), limit)?;
    Ok(json!({
        "count": entries.len(),
        "entries": entries,
    }))
}

fn run_handoff_command(store: &mut ShelfStore, args: &[String]) -> Result<Value, CmdError> {
    let slice = if args.first().map(String::as_str) == Some("list") {
        &args[1..]
    } else {
        args
    };
    let mut to_device: Option<String> = None;
    let mut include_inactive = false;
    let mut i = 0;
    while i < slice.len() {
        match slice[i].as_str() {
            "--json" => {}
            "--all" => include_inactive = true,
            "--to" => {
                i += 1;
                let val = slice.get(i).ok_or_else(|| {
                    CmdError::new(
                        WireErrorCode::InvalidArgument,
                        "--to requires a device name",
                    )
                })?;
                to_device = Some(val.clone());
            }
            other => {
                return Err(CmdError::new(
                    WireErrorCode::InvalidArgument,
                    format!("unknown flag for `shelf inbox handoff list`: {other}"),
                ));
            }
        }
        i += 1;
    }
    let offers = store.list_handoff_offers(to_device.as_deref(), include_inactive, &SystemClock)?;
    Ok(json!({
        "count": offers.len(),
        "offers": offers,
    }))
}

fn run_token_command(store: &mut ShelfStore, args: &[String]) -> Result<Value, CmdError> {
    let Some(action) = args.first().map(String::as_str) else {
        return Err(CmdError::new(
            WireErrorCode::InvalidArgument,
            "usage: shelf inbox token <create --name NAME [--scope read-write|read-only|write-only] [--caps CSV] [--archive] [--max-age-secs N] [--url URL] | list [--all] | revoke ID_OR_NAME>",
        ));
    };
    let rest = &args[1..];
    match action {
        "create" => {
            let mut name: Option<String> = None;
            let mut scope = InboxTokenScope::ReadWrite;
            let mut explicit_caps: Option<Vec<InboxCapability>> = None;
            let mut grant_archive = false;
            let mut max_age_secs: Option<u64> = None;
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
                    "--caps" => {
                        i += 1;
                        let val = rest.get(i).ok_or_else(|| {
                            CmdError::new(
                                WireErrorCode::InvalidArgument,
                                "--caps requires a comma-separated list of capabilities",
                            )
                        })?;
                        let mut parsed = Vec::new();
                        for part in val.split(',') {
                            let trimmed = part.trim();
                            if trimmed.is_empty() {
                                continue;
                            }
                            let cap = InboxCapability::from_str(trimmed).map_err(|msg| {
                                CmdError::new(WireErrorCode::InvalidArgument, msg)
                            })?;
                            parsed.push(cap);
                        }
                        if parsed.is_empty() {
                            return Err(CmdError::new(
                                WireErrorCode::InvalidArgument,
                                "--caps must include at least one valid capability",
                            ));
                        }
                        explicit_caps = Some(parsed);
                    }
                    "--archive" => {
                        grant_archive = true;
                    }
                    "--max-age-secs" => {
                        i += 1;
                        let val = rest.get(i).ok_or_else(|| {
                            CmdError::new(
                                WireErrorCode::InvalidArgument,
                                "--max-age-secs requires an integer",
                            )
                        })?;
                        let secs = val.parse::<u64>().map_err(|_| {
                            CmdError::new(
                                WireErrorCode::InvalidArgument,
                                format!("invalid --max-age-secs: {val}"),
                            )
                        })?;
                        max_age_secs = Some(secs);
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
            let capabilities = if grant_archive {
                let mut caps = explicit_caps.unwrap_or_else(|| scope.default_capabilities());
                caps.push(InboxCapability::ArchiveRead);
                caps.sort();
                caps.dedup();
                Some(caps)
            } else {
                explicit_caps
            };
            let created = store.create_inbox_token_with_options(
                &clean_name,
                scope,
                capabilities,
                max_age_secs,
                &SystemClock,
            )?;
            let setup_url = public_url
                .as_deref()
                .map(|base| format!("{base}/#token={}", created.token));
            let effective_caps = created.record.effective_capabilities();
            let effective_max_age = created.record.effective_max_age_secs();
            Ok(json!({
                "id": created.record.id,
                "name": created.record.name,
                "scope": created.record.scope,
                "capabilities": effective_caps,
                "max_age_secs": effective_max_age,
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
    capabilities: Vec<InboxCapability>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_age_secs: Option<u64>,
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
        let capabilities = r.effective_capabilities();
        let max_age_secs = r.effective_max_age_secs();
        Self {
            id: r.id,
            name: r.name,
            scope: r.scope,
            capabilities,
            max_age_secs,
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
struct RateBucket {
    tokens: f64,
    last_ms: u64,
}

impl RateBucket {
    fn take(&mut self, now_ms: u64, rate_per_min: f64, burst: f64) -> Result<(), u64> {
        let refill_per_ms = rate_per_min / 60_000.0;
        let elapsed_ms = now_ms.saturating_sub(self.last_ms) as f64;
        self.tokens = (self.tokens + elapsed_ms * refill_per_ms).min(burst);
        self.last_ms = now_ms;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            Ok(())
        } else {
            let deficit = 1.0 - self.tokens;
            let retry_ms = deficit / refill_per_ms;
            let retry_secs = (retry_ms / 1_000.0).ceil().max(1.0) as u64;
            Err(retry_secs)
        }
    }
}

#[derive(Debug, Default)]
struct RateLimiters {
    general: HashMap<String, RateBucket>,
    trigger: HashMap<String, RateBucket>,
}

impl RateLimiters {
    fn check(&mut self, token_id: &str, now_ms: u64, is_trigger: bool) -> Result<(), u64> {
        let (map, rate_per_min, burst) = if is_trigger {
            (&mut self.trigger, TRIGGER_RATE_PER_MIN, TRIGGER_RATE_BURST)
        } else {
            (&mut self.general, GENERAL_RATE_PER_MIN, GENERAL_RATE_BURST)
        };
        if map.len() >= MAX_RATE_BUCKETS && !map.contains_key(token_id) {
            let stale_cutoff = now_ms.saturating_sub(120_000);
            map.retain(|_, b| b.last_ms >= stale_cutoff);
            if map.len() >= MAX_RATE_BUCKETS
                && let Some(oldest_key) = map
                    .iter()
                    .min_by_key(|(_, b)| b.last_ms)
                    .map(|(k, _)| k.clone())
            {
                map.remove(&oldest_key);
            }
        }
        let bucket = map.entry(token_id.to_owned()).or_insert(RateBucket {
            tokens: burst,
            last_ms: now_ms,
        });
        bucket.take(now_ms, rate_per_min, burst)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct VectorCacheKey {
    vector_count: u64,
    revision_token: u64,
}

#[derive(Debug)]
struct CachedVectorIndex {
    index: Arc<VectorIndex>,
    key: VectorCacheKey,
    last_used_ms: u64,
}

/// Shared state for a running `shelf inbox` HTTP server.
pub struct InboxState {
    pub store: Mutex<ShelfStore>,
    pub data_dir: PathBuf,
    pub device_id: DeviceId,
    pub clock: Arc<dyn Clock + Send + Sync>,
    upload_permits: Arc<Semaphore>,
    sse_permits: Arc<Semaphore>,
    rate_limiters: Mutex<RateLimiters>,
    vector_cache: Mutex<Option<CachedVectorIndex>>,
    needs_heap_trim: AtomicBool,
    event_wake_tx: broadcast::Sender<()>,
    sense_socket: Option<PathBuf>,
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
        mut store: ShelfStore,
        data_dir: PathBuf,
        device_id: DeviceId,
        clock: Arc<dyn Clock + Send + Sync>,
    ) -> Self {
        store.set_emit_stored_events(true);
        let (event_wake_tx, _) = broadcast::channel(64);
        Self {
            store: Mutex::new(store),
            data_dir,
            device_id,
            clock,
            upload_permits: Arc::new(Semaphore::new(MAX_CONCURRENT_UPLOADS)),
            sse_permits: Arc::new(Semaphore::new(MAX_SSE_CONNS)),
            rate_limiters: Mutex::new(RateLimiters::default()),
            vector_cache: Mutex::new(None),
            needs_heap_trim: AtomicBool::new(false),
            event_wake_tx,
            sense_socket: None,
        }
    }

    /// Overrides the `sense.sock` path (used by tests without mutating process env vars).
    #[must_use]
    pub fn with_sense_socket(mut self, path: PathBuf) -> Self {
        self.sense_socket = Some(path);
        self
    }

    fn check_rate_limit(&self, token_id: &str, is_trigger: bool) -> Result<(), u64> {
        let now_ms = self.clock.now_unix_ms();
        let mut guard = self
            .rate_limiters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.check(token_id, now_ms, is_trigger)
    }

    fn wake_events(&self) {
        drop(self.event_wake_tx.send(()));
    }

    fn evict_idle_vector_cache(&self) -> bool {
        let now_ms = self.clock.now_unix_ms();
        let (dropped, defer_trim, cache_empty) = {
            let mut guard = self
                .vector_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard
                .as_ref()
                .is_some_and(|c| now_ms.saturating_sub(c.last_used_ms) >= VECTOR_IDLE_EVICT_MS)
            {
                let cached = guard.take();
                let still_in_use = cached
                    .as_ref()
                    .is_some_and(|c| Arc::strong_count(&c.index) > 1);
                (cached.is_some(), still_in_use, true)
            } else {
                (false, false, guard.is_none())
            }
        };
        if defer_trim {
            self.needs_heap_trim.store(true, Ordering::Release);
            return true;
        }
        let should_trim =
            dropped || (cache_empty && self.needs_heap_trim.swap(false, Ordering::AcqRel));
        if should_trim {
            if dropped {
                self.needs_heap_trim.store(false, Ordering::Release);
            }
            let store = self
                .store
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            drop(store.trim_memory());
            drop(store);
            shelf_platform::memory::release_unused_heap();
        }
        should_trim
    }

    fn get_or_load_vector_index(
        &self,
        store: &ShelfStore,
    ) -> Result<Option<Arc<VectorIndex>>, shelf_store::StoreError> {
        let (vector_count, revision_token) = store.vector_revision()?;
        if vector_count == 0 {
            let mut guard = self
                .vector_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *guard = None;
            return Ok(None);
        }
        let key = VectorCacheKey {
            vector_count,
            revision_token,
        };
        let now_ms = self.clock.now_unix_ms();
        {
            let mut guard = self
                .vector_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(ref mut cached) = *guard
                && cached.key == key
            {
                cached.last_used_ms = now_ms;
                return Ok(Some(Arc::clone(&cached.index)));
            }
        }
        let loaded = VectorIndex::load_active(store, None, None)?.map(Arc::new);
        let mut guard = self
            .vector_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = loaded.as_ref().map(|index| CachedVectorIndex {
            index: Arc::clone(index),
            key,
            last_used_ms: now_ms,
        });
        Ok(loaded)
    }
}

/// Runs the bounded HTTP/1.1 inbox accept loop until `shutdown` flips to `true`.
pub async fn serve_inbox(
    listener: TcpListener,
    state: Arc<InboxState>,
    mut shutdown: watch::Receiver<bool>,
) {
    let permits = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNS));

    // Background idle reaper drops cached `VectorIndex` + trims SQLite/OS heap after 60 s idle.
    let reaper_state = Arc::clone(&state);
    let mut reaper_shutdown = shutdown.clone();
    let reaper_task = tokio::spawn(async move {
        let mut tick = tokio::time::interval(VECTOR_REAPER_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        tick.tick().await;
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    let s = Arc::clone(&reaper_state);
                    drop(tokio::task::spawn_blocking(move || s.evict_idle_vector_cache()).await);
                }
                changed = reaper_shutdown.changed() => {
                    if changed.is_err() || *reaper_shutdown.borrow() {
                        break;
                    }
                }
            }
        }
    });

    // Single shared `shelf.sock` wake bridge on a dedicated OS thread so it never occupies a slot
    // in Tokio's `max_blocking_threads(4)` pool. Retries every 5 s even if `shelf.sock` does not
    // exist yet so `shelf inbox serve` attaches automatically once `shelf-desktop` starts.
    let (ipc_cancel_tx, ipc_cancel_rx) = std::sync::mpsc::channel::<()>();
    let bridge_state = Arc::clone(&state);
    let bridge_thread = spawn_ipc_bridge_thread(bridge_state, ipc_cancel_rx);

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
                let sse_shutdown = shutdown.clone();
                let is_sse = Arc::new(AtomicBool::new(false));
                let conn_permit = Arc::new(Mutex::new(Some(permit)));
                let service_is_sse = Arc::clone(&is_sse);
                let service_permit = Arc::clone(&conn_permit);
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let service = service_fn(move |req| {
                        let req_state = Arc::clone(&conn_state);
                        let req_is_sse = Arc::clone(&service_is_sse);
                        let req_permit = Arc::clone(&service_permit);
                        let req_shutdown = sse_shutdown.clone();
                        async move {
                            Ok::<Response<InboxBody>, Infallible>(
                                handle_request(req, req_state, req_is_sse, req_permit, req_shutdown).await,
                            )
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
                        _ = async {
                            deadline.as_mut().await;
                            // SSE streams hold their own dedicated `sse_permits` slot and are
                            // exempt from the 120 s regular connection lifetime ceiling.
                            if is_sse.load(Ordering::Acquire) {
                                std::future::pending::<()>().await;
                            }
                        } => {
                            conn.as_mut().graceful_shutdown();
                            drop(timeout(Duration::from_secs(2), &mut conn).await);
                        }
                        _ = conn_shutdown.changed() => {
                            conn.as_mut().graceful_shutdown();
                            drop(timeout(Duration::from_secs(2), &mut conn).await);
                        }
                    }
                    drop(
                        conn_permit
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .take(),
                    );
                });
            }
        }
    }

    drop(ipc_cancel_tx);
    drop(reaper_task.await);
    if let Some(handle) = bridge_thread {
        drop(tokio::task::spawn_blocking(move || drop(handle.join())).await);
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(thread): dedicated shelf.sock wake bridge joined cleanly on serve_inbox shutdown"
)]
fn spawn_ipc_bridge_thread(
    bridge_state: Arc<InboxState>,
    ipc_cancel_rx: std::sync::mpsc::Receiver<()>,
) -> Option<std::thread::JoinHandle<()>> {
    match std::thread::Builder::new()
        .name("shelf-inbox-ipc".into())
        .spawn(move || {
            let req = SubscribeRequest::default();
            loop {
                let outcome = subscribe_events_cancellable(
                    &bridge_state.data_dir,
                    &req,
                    Duration::from_secs(3600),
                    Some(&ipc_cancel_rx),
                    |_| {},
                    |_| {
                        bridge_state.wake_events();
                        true
                    },
                );
                match outcome {
                    SubscribeOutcome::Stopped => break,
                    SubscribeOutcome::Unavailable => {
                        match ipc_cancel_rx.recv_timeout(Duration::from_secs(5)) {
                            Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                        }
                    }
                    SubscribeOutcome::Disconnected | SubscribeOutcome::TimedOut => {
                        match ipc_cancel_rx.recv_timeout(Duration::from_millis(500)) {
                            Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                        }
                    }
                }
            }
        }) {
        Ok(handle) => Some(handle),
        Err(err) => {
            eprintln!("shelf inbox: failed to spawn shelf-inbox-ipc thread: {err}");
            None
        }
    }
}

async fn notify_listener_async(data_dir: PathBuf, event: ShelfNotifyEvent) -> bool {
    let handle = tokio::task::spawn_blocking(move || notify_listener(&data_dir, &event));
    timeout(NOTIFY_LISTENER_TIMEOUT, handle)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or(false)
}

async fn notify_listeners_async(data_dir: PathBuf, item_ids: Vec<ItemId>) -> bool {
    if item_ids.is_empty() {
        return false;
    }
    let handle = tokio::task::spawn_blocking(move || {
        let mut any = false;
        for item_id in item_ids {
            if notify_listener(
                &data_dir,
                &ShelfNotifyEvent::ItemStored {
                    item_id,
                    copied_live: false,
                },
            ) {
                any = true;
            }
        }
        any
    });
    timeout(NOTIFY_LISTENER_TIMEOUT, handle)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or(false)
}

fn route_template(method: &Method, path: &str) -> &'static str {
    match (method, path) {
        (&Method::GET, "/me") => "/me",
        (&Method::GET, "/now") => "/now",
        (&Method::GET, "/search") => "/search",
        (&Method::POST, "/clip") => "/clip",
        (&Method::GET, "/events") => "/events",
        (&Method::POST, "/trigger") => "/trigger",
        (&Method::POST | &Method::GET, "/handoff") => "/handoff",
        (&Method::GET, p) if p.starts_with("/item/") => {
            let tail = &p["/item/".len()..];
            if tail.ends_with("/thumb") && tail.len() > "/thumb".len() {
                "/item/:id/thumb"
            } else if tail.ends_with("/raw") && tail.len() > "/raw".len() {
                "/item/:id/raw"
            } else if !tail.contains('/') && !tail.is_empty() {
                "/item/:id"
            } else {
                "/unknown"
            }
        }
        _ => "/unknown",
    }
}

fn audit_item_id_for_route(path: &str) -> Option<ItemId> {
    let tail = path.strip_prefix("/item/")?;
    let id_part = tail
        .strip_suffix("/thumb")
        .or_else(|| tail.strip_suffix("/raw"))
        .unwrap_or(tail);
    if id_part.contains('/') {
        return None;
    }
    ItemId::from_str(id_part).ok()
}

fn record_audit_sync(
    state: &InboxState,
    token: &InboxTokenRecord,
    method: &Method,
    template: &'static str,
    status: StatusCode,
    item_id: Option<ItemId>,
) {
    let mut store = state
        .store
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    drop(store.record_inbox_audit(
        &token.id,
        &token.name,
        method.as_str(),
        template,
        status.as_u16(),
        item_id,
        state.clock.as_ref(),
    ));
}

async fn record_audit(
    state: Arc<InboxState>,
    token: InboxTokenRecord,
    method: Method,
    template: &'static str,
    status: StatusCode,
    item_id: Option<ItemId>,
) {
    drop(
        tokio::task::spawn_blocking(move || {
            record_audit_sync(&state, &token, &method, template, status, item_id);
        })
        .await,
    );
}

async fn handle_request(
    req: Request<Incoming>,
    state: Arc<InboxState>,
    is_sse: Arc<AtomicBool>,
    conn_permit: Arc<Mutex<Option<OwnedSemaphorePermit>>>,
    shutdown_rx: watch::Receiver<bool>,
) -> Response<InboxBody> {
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

    // Phone tokens can never delete or mutate existing clips.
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

    // Public static UI shell, Service Worker, and unauthenticated liveness check (zero clip data).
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
            "/sw.js" => {
                let mut resp = static_response(
                    UI_SW_JS.as_bytes(),
                    "application/javascript; charset=utf-8",
                    false,
                );
                resp.headers_mut().insert(
                    HeaderName::from_static("service-worker-allowed"),
                    HeaderValue::from_static("/"),
                );
                return resp;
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

    let template = route_template(&method, &path);
    let is_trigger = template == "/trigger";
    let mut audit_item_id = audit_item_id_for_route(&path);

    // Per-token rate limiting (general: 120/60s burst 40; /trigger: 10/60s burst 5).
    if let Err(retry_secs) = state.check_rate_limit(&token.id, is_trigger) {
        let mut headers = Vec::new();
        if let Ok(hv) = HeaderValue::from_str(&retry_secs.to_string()) {
            headers.push((RETRY_AFTER, hv));
        }
        let resp = json_response(
            StatusCode::TOO_MANY_REQUESTS,
            &json!({
                "error": "rate_limited",
                "retry_after_secs": retry_secs,
            }),
            &headers,
        );
        record_audit(state, token, method, template, resp.status(), audit_item_id).await;
        return resp;
    }

    let resp = match (method.clone(), path.as_str()) {
        (Method::GET, "/me") => json_response(
            StatusCode::OK,
            &json!({
                "device": token.name,
                "scope": token.scope,
                "capabilities": token.effective_capabilities(),
                "max_age_secs": token.effective_max_age_secs(),
            }),
            &[],
        ),
        (Method::GET, "/now") => {
            if !token.has_capability(InboxCapability::NowRead) {
                forbidden(&token, "token lacks now:read capability")
            } else {
                let accept_plain = req
                    .headers()
                    .get(ACCEPT)
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|s| s.contains("text/plain") && !s.contains("application/json"));
                match parse_query_params(&query_raw) {
                    Err(msg) => bad_request(&msg),
                    Ok(params) => match params.get("format").map(String::as_str) {
                        Some("text") => {
                            let (r, id) = handle_now(Arc::clone(&state), token.clone(), true).await;
                            audit_item_id = id;
                            r
                        }
                        Some("json") => {
                            let (r, id) =
                                handle_now(Arc::clone(&state), token.clone(), false).await;
                            audit_item_id = id;
                            r
                        }
                        Some(other) => {
                            bad_request(&format!("invalid format {other:?}; expected json or text"))
                        }
                        None => {
                            let (r, id) =
                                handle_now(Arc::clone(&state), token.clone(), accept_plain).await;
                            audit_item_id = id;
                            r
                        }
                    },
                }
            }
        }
        (Method::GET, "/search") => {
            if !token.has_capability(InboxCapability::SearchRead) {
                forbidden(&token, "token lacks search:read capability")
            } else {
                match parse_query_params(&query_raw) {
                    Err(msg) => bad_request(&msg),
                    Ok(params) => handle_search(Arc::clone(&state), token.clone(), params).await,
                }
            }
        }
        (Method::POST, "/clip") => {
            if !token.has_capability(InboxCapability::ClipWrite) {
                forbidden(&token, "token lacks clip:write capability")
            } else {
                let (r, id) =
                    handle_post_clip(req, Arc::clone(&state), token.clone(), candidate).await;
                audit_item_id = id;
                r
            }
        }
        (Method::GET, "/events") => {
            if !token.has_capability(InboxCapability::EventsSubscribe) {
                forbidden(&token, "token lacks events:subscribe capability")
            } else {
                let params = match parse_query_params(&query_raw) {
                    Ok(p) => p,
                    Err(msg) => {
                        let resp = bad_request(&msg);
                        record_audit(state, token, method, template, resp.status(), None).await;
                        return resp;
                    }
                };
                let last_event_id_hdr = req
                    .headers()
                    .get("last-event-id")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                let resp = handle_events(
                    Arc::clone(&state),
                    token.clone(),
                    candidate,
                    last_event_id_hdr,
                    params,
                    is_sse,
                    conn_permit,
                    shutdown_rx,
                )
                .await;
                record_audit(state, token, method, template, resp.status(), None).await;
                return resp;
            }
        }
        (Method::POST, "/trigger") => {
            if !token.has_capability(InboxCapability::Trigger) {
                forbidden(&token, "token lacks trigger capability")
            } else {
                let (r, id) =
                    handle_trigger(req, Arc::clone(&state), token.clone(), candidate).await;
                audit_item_id = id;
                r
            }
        }
        (Method::POST, "/handoff") => {
            if !token.has_capability(InboxCapability::HandoffOffer) {
                forbidden(&token, "token lacks handoff:offer capability")
            } else {
                let (r, id) =
                    handle_post_handoff(req, Arc::clone(&state), token.clone(), candidate).await;
                audit_item_id = id;
                r
            }
        }
        (Method::GET, "/handoff") => {
            if !token.has_capability(InboxCapability::HandoffOffer) {
                forbidden(&token, "token lacks handoff:offer capability")
            } else {
                match parse_query_params(&query_raw) {
                    Err(msg) => bad_request(&msg),
                    Ok(params) => {
                        handle_get_handoff(Arc::clone(&state), token.clone(), params).await
                    }
                }
            }
        }
        (Method::GET, p) if p.starts_with("/item/") => {
            if !can_read_items(&token) {
                forbidden(&token, "token lacks now:read or search:read capability")
            } else {
                let tail = &p["/item/".len()..];
                if let Some(id_str) = tail.strip_suffix("/thumb") {
                    handle_item_thumb(Arc::clone(&state), token.clone(), id_str.to_owned()).await
                } else if let Some(id_str) = tail.strip_suffix("/raw") {
                    handle_item_raw(Arc::clone(&state), token.clone(), id_str.to_owned()).await
                } else if !tail.contains('/') && !tail.is_empty() {
                    handle_item_detail(Arc::clone(&state), token.clone(), tail.to_owned()).await
                } else {
                    not_found_json("unknown item route")
                }
            }
        }
        _ => not_found_json("route not found"),
    };

    record_audit(state, token, method, template, resp.status(), audit_item_id).await;
    resp
}

fn can_read_items(token: &InboxTokenRecord) -> bool {
    token.has_capability(InboxCapability::NowRead)
        || token.has_capability(InboxCapability::SearchRead)
}

fn recent_or_saved_cutoff(token: &InboxTokenRecord, now_ms: u64) -> Option<u64> {
    token
        .effective_max_age_secs()
        .map(|secs| now_ms.saturating_sub(secs.saturating_mul(1_000)))
}

fn tighten_cutoff(existing: Option<u64>, required: Option<u64>) -> Option<u64> {
    match (existing, required) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    }
}

async fn handle_now(
    state: Arc<InboxState>,
    token: InboxTokenRecord,
    want_text: bool,
) -> (Response<InboxBody>, Option<ItemId>) {
    let token_for_work = token.clone();
    let res = tokio::task::spawn_blocking(move || {
        let store = state
            .store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let policy = phone_read_policy(&store)?;
        let cutoff = recent_or_saved_cutoff(&token_for_work, state.clock.now_unix_ms());
        let query = ParsedQuery {
            recent_or_saved_after_ms: cutoff,
            ..Default::default()
        };
        let page = store.search_for_agent_after(&query, &policy, 1, None)?;
        let Some(item) = page.items.into_iter().next() else {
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
                    id: item.id,
                    kind: item.kind,
                    presence,
                },
            });
        }
        let views = build_item_views(
            &store,
            &state.device_id,
            std::slice::from_ref(&item),
            Some(NOW_INLINE_TEXT_BYTES),
            true,
        )?;
        let Some(view) = views.into_iter().next() else {
            return Ok(NowOutcome::Empty);
        };
        Ok(NowOutcome::Json {
            id: item.id,
            view: Box::new(view),
        })
    })
    .await;

    match res {
        Ok(Ok(NowOutcome::Empty)) if want_text => (empty_no_content(None, None), None),
        Ok(Ok(NowOutcome::NoPlainText { id, kind, presence })) => {
            (empty_no_content(Some(kind), Some(presence)), Some(id))
        }
        Ok(Ok(NowOutcome::PlainText {
            text,
            truncated,
            id,
            kind,
        })) => {
            let mut resp = Response::new(full_body(text));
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
            (resp, Some(id))
        }
        Ok(Ok(NowOutcome::Empty)) => (
            json_response(
                StatusCode::OK,
                &json!({
                    "device": token.name,
                    "scope": token.scope,
                    "capabilities": token.effective_capabilities(),
                    "item": Value::Null,
                }),
                &[],
            ),
            None,
        ),
        Ok(Ok(NowOutcome::Json { id, view })) => (
            json_response(
                StatusCode::OK,
                &json!({
                    "device": token.name,
                    "scope": token.scope,
                    "capabilities": token.effective_capabilities(),
                    "item": view,
                }),
                &[],
            ),
            Some(id),
        ),
        Ok(Err(err)) => (internal_error("now", &err), None),
        Err(err) => (internal_error("now_join", &err), None),
    }
}

enum NowOutcome {
    Empty,
    NoPlainText {
        id: ItemId,
        kind: ContentKind,
        presence: &'static str,
    },
    PlainText {
        text: String,
        truncated: bool,
        id: ItemId,
        kind: ContentKind,
    },
    Json {
        id: ItemId,
        view: Box<InboxItemView>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SearchMode {
    Exact,
    Meaning,
    Hybrid,
}

impl SearchMode {
    fn parse(raw: Option<&str>) -> Result<Self, &'static str> {
        match raw.map(str::trim).filter(|s| !s.is_empty()) {
            None | Some("exact") => Ok(Self::Exact),
            Some("meaning") => Ok(Self::Meaning),
            Some("hybrid") => Ok(Self::Hybrid),
            Some(_) => Err("invalid mode; expected exact, meaning, or hybrid"),
        }
    }
}

async fn handle_search(
    state: Arc<InboxState>,
    token: InboxTokenRecord,
    params: HashMap<String, String>,
) -> Response<InboxBody> {
    let query_text = params.get("q").cloned().unwrap_or_default();
    let mode = match SearchMode::parse(params.get("mode").map(String::as_str)) {
        Ok(m) => m,
        Err(msg) => return bad_request(msg),
    };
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

    // Phase 1: lock store briefly for exact search + VectorIndex cache lookup, then drop lock.
    let phase1_state = Arc::clone(&state);
    let phase1_token = token.clone();
    let phase1 = tokio::task::spawn_blocking(move || {
        let store = phase1_state
            .store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let policy = phone_read_policy(&store)?;
        let now_ms = phase1_state.clock.now_unix_ms();
        let cutoff = recent_or_saved_cutoff(&phase1_token, now_ms);
        let mut parsed = store.parse_query(&query_text, phase1_state.clock.as_ref())?;
        if let Some(k) = kind {
            parsed.kind = Some(k);
        }
        parsed.recent_or_saved_after_ms = tighten_cutoff(parsed.recent_or_saved_after_ms, cutoff);

        let mut items: Vec<InboxItemView> = Vec::new();
        let mut exact_ids: HashSet<ItemId> = HashSet::new();
        let mut next_cursor: Option<String> = None;

        if mode != SearchMode::Meaning {
            let page = store.search_for_agent_after(&parsed, &policy, limit, cursor)?;
            exact_ids.extend(page.items.iter().map(|it| it.id));
            items = build_item_views(&store, &phase1_state.device_id, &page.items, None, false)?;
            for view in &mut items {
                view.match_source = Some("exact");
            }
            next_cursor = page.next.map(|c| c.encode());
        }

        let embed_text = free_text_query(&parsed);
        let meaning_limit = if mode == SearchMode::Hybrid {
            limit.saturating_sub(items.len())
        } else {
            limit
        };
        let want_meaning = matches!(mode, SearchMode::Meaning | SearchMode::Hybrid)
            && cursor.is_none()
            && !embed_text.is_empty()
            && meaning_limit > 0;

        let mut meaning_status: Option<MeaningStatus> = None;
        let mut meaning_note: Option<String> = None;
        let mut index: Option<Arc<VectorIndex>> = None;

        if want_meaning {
            match phase1_state.get_or_load_vector_index(&store)? {
                None => {
                    meaning_status = Some(MeaningStatus::NoVectorsIndexed);
                    meaning_note =
                        Some("No vectors indexed yet; run 'shelf-sense embed' first.".to_owned());
                }
                Some(loaded) => {
                    index = Some(loaded);
                }
            }
        }

        Ok::<SearchPhase1, shelf_store::StoreError>(SearchPhase1 {
            items,
            exact_ids,
            next_cursor,
            parsed,
            policy,
            embed_text,
            meaning_limit,
            index,
            meaning_status,
            meaning_note,
        })
    })
    .await;

    let mut data = match phase1 {
        Ok(Ok(p)) => p,
        Ok(Err(err)) => return internal_error("search", &err),
        Err(err) => return internal_error("search_join", &err),
    };

    // Phase 2: fetch query embedding from `sense.sock` WITHOUT holding `state.store.lock()`.
    if let Some(index) = data.index.take() {
        let (sock_path, allow_spawn) = match state.sense_socket.as_deref() {
            Some(sock) => (sock.to_path_buf(), false),
            None => {
                let (sock, is_override) = resolve_sense_socket(&state.data_dir);
                (sock, should_auto_spawn_sense(is_override))
            }
        };
        let data_dir = state.data_dir.clone();
        let embed_text = data.embed_text.clone();
        let emb_res = tokio::task::spawn_blocking(move || {
            fetch_query_embedding(&sock_path, &data_dir, &embed_text, allow_spawn)
        })
        .await;

        match emb_res {
            Ok(Ok(embedded)) => {
                // Phase 3: re-acquire store lock briefly for pure CPU scoring + SQLite hydration.
                let phase3_state = Arc::clone(&state);
                let parsed = data.parsed;
                let policy = data.policy;
                let exact_ids = data.exact_ids;
                let meaning_limit = data.meaning_limit;
                let tok_name = token.name;
                let rank_res = tokio::task::spawn_blocking(move || {
                    let mut store = phase3_state
                        .store
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let fake = FakePlatform::new();
                    let ops = ShelfOps {
                        store: &mut store,
                        clipboard: &fake,
                        injector: &fake,
                        clock: phase3_state.clock.as_ref(),
                        data_dir: phase3_state.data_dir.clone(),
                        device_id: phase3_state.device_id.clone(),
                        agent_name: tok_name,
                        explicit_agent: false,
                    };
                    let outcome = rank_meaning_hits_with_policy(
                        &ops,
                        &parsed,
                        &policy,
                        meaning_limit,
                        DEFAULT_MEANING_MIN_SCORE,
                        &exact_ids,
                        index.as_ref(),
                        &embedded,
                    );
                    let (status, note, views) = match outcome {
                        Ok(out) => {
                            let mut hit_items = Vec::with_capacity(out.items.len());
                            let mut hit_scores = Vec::with_capacity(out.items.len());
                            for hit in out.items {
                                if let Ok(id) = ItemId::from_str(&hit.item.id)
                                    && let Some(item) = store.get_item(id)?
                                    && item.deleted_at_ms.is_none()
                                {
                                    hit_items.push(item);
                                    hit_scores.push(hit.score);
                                }
                            }
                            let mut views = build_item_views(
                                &store,
                                &phase3_state.device_id,
                                &hit_items,
                                None,
                                false,
                            )?;
                            for (view, score) in views.iter_mut().zip(hit_scores) {
                                view.match_source = Some("meaning");
                                view.score = Some(score);
                            }
                            (Some(out.status), out.note, views)
                        }
                        Err(err) => (
                            Some(MeaningStatus::SenseUnavailable),
                            Some(err.message),
                            Vec::new(),
                        ),
                    };
                    Ok::<_, shelf_store::StoreError>((status, note, views))
                })
                .await;

                match rank_res {
                    Ok(Ok((status, note, views))) => {
                        data.meaning_status = status;
                        data.meaning_note = note;
                        data.items.extend(views);
                    }
                    Ok(Err(err)) => return internal_error("search_rank", &err),
                    Err(err) => return internal_error("search_rank_join", &err),
                }
            }
            Ok(Err(degraded)) => {
                data.meaning_status = Some(degraded.status);
                data.meaning_note = degraded.note;
            }
            Err(err) => return internal_error("search_embed_join", &err),
        }
    }

    let mut payload = json!({
        "count": data.items.len(),
        "items": data.items,
        "has_more": data.next_cursor.is_some(),
        "next_cursor": data.next_cursor,
    });
    if let Some(status) = data.meaning_status {
        payload["meaning_status"] = json!(status);
    }
    if let Some(note) = data.meaning_note {
        payload["meaning_note"] = json!(note);
    }
    json_response(StatusCode::OK, &payload, &[])
}

struct SearchPhase1 {
    items: Vec<InboxItemView>,
    exact_ids: HashSet<ItemId>,
    next_cursor: Option<String>,
    parsed: ParsedQuery,
    policy: AgentPolicy,
    embed_text: String,
    meaning_limit: usize,
    index: Option<Arc<VectorIndex>>,
    meaning_status: Option<MeaningStatus>,
    meaning_note: Option<String>,
}

async fn handle_item_detail(
    state: Arc<InboxState>,
    token: InboxTokenRecord,
    id_str: String,
) -> Response<InboxBody> {
    let Ok(item_id) = ItemId::from_str(&id_str) else {
        return bad_request("invalid clip UUID");
    };
    let res = tokio::task::spawn_blocking(move || {
        let store = state
            .store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let policy = phone_read_policy(&store)?;
        let cutoff = recent_or_saved_cutoff(&token, state.clock.now_unix_ms());
        let Some(item) = item_visible_under_policy(&store, &policy, item_id, cutoff)? else {
            return Ok::<Option<InboxItemView>, shelf_store::StoreError>(None);
        };
        let mut views = build_item_views(
            &store,
            &state.device_id,
            std::slice::from_ref(&item),
            Some(ITEM_INLINE_TEXT_BYTES),
            true,
        )?;
        let Some(mut view) = views.pop() else {
            return Ok(None);
        };
        if let Some(members) =
            expand_handful_members(&store, &state.device_id, &item, &policy, cutoff)?
        {
            let summary = render_filtered_handful_summary(view.title.as_deref(), &members);
            view.preview_text = preview_from_summary(&summary);
            view.text = Some(summary);
            view.truncated = false;
            view.handful_members = Some(members);
        }
        Ok(Some(view))
    })
    .await;

    match res {
        Ok(Ok(Some(view))) => json_response(StatusCode::OK, &json!(view), &[]),
        Ok(Ok(None)) => not_found_json("clip not found"),
        Ok(Err(err)) => internal_error("item_detail", &err),
        Err(err) => internal_error("item_detail_join", &err),
    }
}

async fn handle_item_thumb(
    state: Arc<InboxState>,
    token: InboxTokenRecord,
    id_str: String,
) -> Response<InboxBody> {
    let Ok(item_id) = ItemId::from_str(&id_str) else {
        return bad_request("invalid clip UUID");
    };
    let res = tokio::task::spawn_blocking(move || {
        let store = state
            .store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cutoff = recent_or_saved_cutoff(&token, state.clock.now_unix_ms());
        let Some(item) = load_phone_visible_item(&store, item_id, cutoff)? else {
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
            let mut resp = Response::new(full_body(bytes));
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

async fn handle_item_raw(
    state: Arc<InboxState>,
    token: InboxTokenRecord,
    id_str: String,
) -> Response<InboxBody> {
    let Ok(item_id) = ItemId::from_str(&id_str) else {
        return bad_request("invalid clip UUID");
    };
    let res = tokio::task::spawn_blocking(move || {
        let store = state
            .store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cutoff = recent_or_saved_cutoff(&token, state.clock.now_unix_ms());
        let Some(item) = load_phone_visible_item(&store, item_id, cutoff)? else {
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
            let mut resp = Response::new(full_body(bytes));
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
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    handful: bool,
    #[serde(default)]
    items: Option<Vec<JsonClipInput>>,
}

enum PostSingleOutcome {
    View {
        id: ItemId,
        view: Box<InboxItemView>,
        deduplicated: bool,
        notify_id: Option<ItemId>,
    },
    MinimalReceipt {
        id: ItemId,
        kind: ContentKind,
        byte_size: u64,
        replayed: bool,
        notify_id: Option<ItemId>,
    },
    IdempotencyConflict,
    IdempotencyGone,
    Empty,
}

enum PostWriteOutcome {
    Single(PostSingleOutcome),
    Batch {
        entries: Vec<Value>,
        handful: Option<Value>,
        notify_ids: Vec<ItemId>,
        first_id: Option<ItemId>,
        all_deduplicated: bool,
        had_conflict: bool,
    },
    TokenRevoked,
}

async fn handle_post_clip(
    req: Request<Incoming>,
    state: Arc<InboxState>,
    token: InboxTokenRecord,
    raw_bearer: String,
) -> (Response<InboxBody>, Option<ItemId>) {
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
        "multipart/form-data" => MAX_MULTIPART_BODY_BYTES,
        _ => {
            return (
                json_response(
                    StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    &json!({
                        "error": "unsupported_media_type",
                        "message": format!("unsupported Content-Type {media_type:?}; use text/plain, application/json, multipart/form-data, image/png, image/jpeg, image/webp, or image/gif")
                    }),
                    &[],
                ),
                None,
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
        return (
            json_response(
                StatusCode::SERVICE_UNAVAILABLE,
                &json!({
                    "error": "busy",
                    "message": "too many concurrent uploads; retry shortly"
                }),
                &[],
            ),
            None,
        );
    };
    let Ok(_upload_permit) = upload_permit else {
        return (
            internal_error("upload_permit", &"upload semaphore closed"),
            None,
        );
    };

    let limited = Limited::new(req.into_body(), max_body);
    let body_bytes = match timeout(BODY_READ_TIMEOUT, limited.collect()).await {
        Ok(Ok(collected)) => collected.to_bytes(),
        Ok(Err(err)) => {
            if err.downcast_ref::<LengthLimitError>().is_some() {
                return (
                    json_response(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        &json!({
                            "error": "payload_too_large",
                            "message": format!("payload exceeds {max_body} byte limit")
                        }),
                        &[],
                    ),
                    None,
                );
            }
            return (
                bad_request(&format!("failed to read request body: {err}")),
                None,
            );
        }
        Err(_) => {
            return (
                json_response(
                    StatusCode::REQUEST_TIMEOUT,
                    &json!({
                        "error": "request_timeout",
                        "message": "timed out reading request body"
                    }),
                    &[],
                ),
                None,
            );
        }
    };

    if body_bytes.is_empty() {
        return (bad_request("request body must not be empty"), None);
    }

    let parsed_submission = match parse_clip_submission(
        &raw_ct,
        &media_type,
        &body_bytes,
        header_title,
        header_url,
        header_save,
        header_idem,
    ) {
        Ok(p) => p,
        Err((status, msg)) => {
            return (
                json_response(
                    status,
                    &json!({ "error": "invalid_clip", "message": msg }),
                    &[],
                ),
                None,
            );
        }
    };

    let write_state = Arc::clone(&state);
    let can_read = can_read_items(&token);
    let res = tokio::task::spawn_blocking(move || {
        let mut store = write_state
            .store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        // Re-verify token is still active after body streaming (up to 30 s).
        let Some(fresh_tok) = store.verify_inbox_token(&raw_bearer)? else {
            return Ok::<PostWriteOutcome, shelf_store::StoreError>(PostWriteOutcome::TokenRevoked);
        };
        if !fresh_tok.has_capability(InboxCapability::ClipWrite) {
            return Ok(PostWriteOutcome::TokenRevoked);
        }

        // Observe out-of-process `shelf mirror` toggles before ingesting writes.
        if let Err(err) = store.refresh_mirror_if_changed() {
            eprintln!("shelf inbox: mirror config refresh failed: {err}");
        }

        match parsed_submission {
            ClipSubmission::Single(clip) => Ok(PostWriteOutcome::Single(ingest_one_clip(
                &mut store,
                &write_state,
                &fresh_tok,
                can_read,
                clip,
            )?)),
            ClipSubmission::Batch {
                clips,
                handful,
                title: batch_title,
                save: batch_save,
                idempotency_key: batch_idem,
            } => {
                // Reject duplicate non-empty per-item idempotency keys before any mutation.
                let mut seen_item_idems: HashSet<&str> = HashSet::with_capacity(clips.len());
                for clip in &clips {
                    if let Some(ref item_key) = clip.idempotency_key
                        && !seen_item_idems.insert(item_key.as_str())
                    {
                        return Ok(PostWriteOutcome::Batch {
                            entries: vec![json!({ "error": "duplicate_item_idempotency_key" })],
                            handful: None,
                            notify_ids: Vec::new(),
                            first_id: None,
                            all_deduplicated: false,
                            had_conflict: true,
                        });
                    }
                }

                // Compute canonical batch digest and pre-check batch receipt BEFORE storing any clip.
                let batch_digest_hex = batch_idem.as_ref().map(|_| {
                    canonical_batch_digest(handful, batch_title.as_deref(), batch_save, &clips)
                });
                if let (Some(b_key), Some(b_digest)) =
                    (batch_idem.as_deref(), batch_digest_hex.as_deref())
                {
                    let receipt_key = batch_receipt_idem_key(b_key);
                    match store.lookup_inbox_idempotency(&fresh_tok.id, &receipt_key, b_digest)? {
                        InboxIdempotencyLookup::Conflict => {
                            return Ok(PostWriteOutcome::Batch {
                                entries: vec![json!({ "error": "idempotency_conflict" })],
                                handful: None,
                                notify_ids: Vec::new(),
                                first_id: None,
                                all_deduplicated: false,
                                had_conflict: true,
                            });
                        }
                        InboxIdempotencyLookup::Match(receipt) => {
                            return build_batch_replay_outcome(
                                &store,
                                &write_state,
                                &fresh_tok,
                                can_read,
                                handful,
                                receipt,
                                b_key,
                                &clips,
                            );
                        }
                        InboxIdempotencyLookup::Miss => {}
                    }
                }

                // Pre-check idempotency conflicts across every item before writing any item.
                for (idx, clip) in clips.iter().enumerate() {
                    let eff_key = clip
                        .idempotency_key
                        .as_deref()
                        .map(str::to_owned)
                        .or_else(|| batch_idem.as_deref().map(|k| batch_item_idem_key(k, idx)));
                    if let Some(ref key) = eff_key {
                        let digest_hex = hex_encode(&clip.digest());
                        if matches!(
                            store.lookup_inbox_idempotency(&fresh_tok.id, key, &digest_hex)?,
                            InboxIdempotencyLookup::Conflict
                        ) {
                            return Ok(PostWriteOutcome::Batch {
                                entries: vec![json!({ "error": "idempotency_conflict" })],
                                handful: None,
                                notify_ids: Vec::new(),
                                first_id: None,
                                all_deduplicated: false,
                                had_conflict: true,
                            });
                        }
                    }
                }
                struct CollectedMember {
                    item_id: ItemId,
                    role: Option<String>,
                    short_id: String,
                    kind: &'static str,
                    preview: String,
                }
                let mut entries = Vec::with_capacity(clips.len());
                let mut notify_ids = Vec::with_capacity(clips.len() + usize::from(handful));
                let mut first_meta: Option<(ItemId, ContentKind, u64)> = None;
                let mut handful_meta: Option<(ItemId, ContentKind, u64)> = None;
                let mut all_deduplicated = !clips.is_empty();
                let mut had_conflict = false;
                let mut had_incomplete = false;
                let mut seen_member_ids: HashSet<ItemId> = HashSet::with_capacity(clips.len());
                let mut collected_members: Vec<CollectedMember> = if handful {
                    Vec::with_capacity(clips.len())
                } else {
                    Vec::new()
                };
                for (idx, mut clip) in clips.into_iter().enumerate() {
                    let role = clip.role.take();
                    if clip.idempotency_key.is_none()
                        && let Some(ref b_key) = batch_idem
                    {
                        clip.idempotency_key = Some(batch_item_idem_key(b_key, idx));
                    }
                    match ingest_one_clip(&mut store, &write_state, &fresh_tok, can_read, clip)? {
                        PostSingleOutcome::View {
                            id,
                            view,
                            deduplicated,
                            notify_id,
                        } => {
                            if first_meta.is_none() {
                                first_meta = Some((id, view.kind, view.byte_size));
                            }
                            if let Some(nid) = notify_id {
                                notify_ids.push(nid);
                            }
                            if !deduplicated {
                                all_deduplicated = false;
                            }
                            if handful && seen_member_ids.insert(id) {
                                collected_members.push(CollectedMember {
                                    item_id: id,
                                    role,
                                    short_id: view.short_id.clone(),
                                    kind: view.kind.as_str(),
                                    preview: view.preview_text.clone(),
                                });
                            }
                            entries.push(json!({
                                "item": view,
                                "deduplicated": deduplicated,
                            }));
                        }
                        PostSingleOutcome::MinimalReceipt {
                            id,
                            kind,
                            byte_size,
                            replayed,
                            notify_id,
                        } => {
                            if first_meta.is_none() {
                                first_meta = Some((id, kind, byte_size));
                            }
                            if let Some(nid) = notify_id {
                                notify_ids.push(nid);
                            }
                            if !replayed {
                                all_deduplicated = false;
                            }
                            if handful && seen_member_ids.insert(id) {
                                collected_members.push(CollectedMember {
                                    item_id: id,
                                    role,
                                    short_id: short_id(id),
                                    kind: kind.as_str(),
                                    preview: String::new(),
                                });
                            }
                            entries.push(json!({
                                "item": {
                                    "id": id.to_string(),
                                    "short_id": short_id(id),
                                    "kind": kind,
                                    "byte_size": byte_size,
                                },
                                "stored": true,
                                "deduplicated": replayed,
                            }));
                        }
                        PostSingleOutcome::IdempotencyConflict => {
                            all_deduplicated = false;
                            had_conflict = true;
                            entries.push(json!({
                                "error": "idempotency_conflict",
                            }));
                        }
                        PostSingleOutcome::IdempotencyGone => {
                            all_deduplicated = false;
                            had_incomplete = true;
                            entries.push(json!({
                                "error": "clip_deleted",
                            }));
                        }
                        PostSingleOutcome::Empty => {
                            all_deduplicated = false;
                            had_incomplete = true;
                        }
                    }
                }
                let mut handful_json: Option<Value> = None;
                if handful && !had_conflict && !collected_members.is_empty() {
                    let manifest_members: Vec<HandfulMember> = collected_members
                        .iter()
                        .map(|m| HandfulMember {
                            item_id: m.item_id,
                            role: m.role.clone(),
                        })
                        .collect();
                    let manifest =
                        HandfulManifest::new(batch_title, manifest_members).map_err(|msg| {
                            shelf_store::StoreError::Io(std::io::Error::new(
                                std::io::ErrorKind::InvalidInput,
                                msg,
                            ))
                        })?;
                    let manifest_json = manifest
                        .to_json_bytes()
                        .map_err(|e| shelf_store::StoreError::Io(std::io::Error::other(e)))?;
                    let summaries: Vec<HandfulPlainSummary<'_>> = collected_members
                        .iter()
                        .map(|m| HandfulPlainSummary {
                            short_id: m.short_id.as_str(),
                            role: m.role.as_deref(),
                            kind: m.kind,
                            preview: m.preview.as_str(),
                        })
                        .collect();
                    let plain_text =
                        render_handful_plain_text(manifest.title.as_deref(), &summaries);
                    let handful_clip = ParsedClip {
                        representations: vec![
                            RawRepresentation {
                                uti: PLAIN_TEXT.to_owned(),
                                bytes: plain_text.into_bytes(),
                            },
                            RawRepresentation {
                                uti: HANDFUL_UTI.to_owned(),
                                bytes: manifest_json,
                            },
                        ],
                        title: manifest.title,
                        save: batch_save,
                        role: None,
                        idempotency_key: batch_idem.as_deref().map(batch_handful_idem_key),
                    };
                    match ingest_one_clip(
                        &mut store,
                        &write_state,
                        &fresh_tok,
                        can_read,
                        handful_clip,
                    )? {
                        PostSingleOutcome::View {
                            id,
                            view,
                            deduplicated,
                            notify_id,
                        } => {
                            handful_meta = Some((id, view.kind, view.byte_size));
                            if let Some(nid) = notify_id {
                                notify_ids.push(nid);
                            }
                            if !deduplicated {
                                all_deduplicated = false;
                            }
                            handful_json = Some(json!({
                                "item": view,
                                "members": manifest.members,
                            }));
                        }
                        PostSingleOutcome::MinimalReceipt {
                            id,
                            kind,
                            byte_size,
                            replayed,
                            notify_id,
                        } => {
                            handful_meta = Some((id, kind, byte_size));
                            if let Some(nid) = notify_id {
                                notify_ids.push(nid);
                            }
                            if !replayed {
                                all_deduplicated = false;
                            }
                            handful_json = Some(json!({
                                "item": {
                                    "id": id.to_string(),
                                    "short_id": short_id(id),
                                    "kind": kind,
                                    "byte_size": byte_size,
                                },
                                "members": manifest.members,
                            }));
                        }
                        PostSingleOutcome::IdempotencyConflict => {
                            all_deduplicated = false;
                            had_conflict = true;
                            handful_json = Some(json!({
                                "error": "idempotency_conflict",
                            }));
                        }
                        PostSingleOutcome::IdempotencyGone => {
                            all_deduplicated = false;
                            had_incomplete = true;
                            handful_json = Some(json!({
                                "error": "clip_deleted",
                                "members": manifest.members,
                            }));
                        }
                        PostSingleOutcome::Empty => {
                            all_deduplicated = false;
                            had_incomplete = true;
                        }
                    }
                }
                let receipt_target = if handful { handful_meta } else { first_meta };
                if let (Some(b_key), Some(b_digest), Some((rid, rkind, rbytes))) = (
                    batch_idem.as_deref(),
                    batch_digest_hex.as_deref(),
                    receipt_target,
                ) && !had_conflict
                    && !had_incomplete
                {
                    let receipt_key = batch_receipt_idem_key(b_key);
                    store.record_inbox_idempotency(
                        &fresh_tok.id,
                        &receipt_key,
                        b_digest,
                        rid,
                        rkind,
                        rbytes,
                        write_state.clock.as_ref(),
                    )?;
                }
                Ok(PostWriteOutcome::Batch {
                    entries,
                    handful: handful_json,
                    notify_ids,
                    first_id: receipt_target.map(|(id, _, _)| id),
                    all_deduplicated,
                    had_conflict,
                })
            }
        }
    })
    .await;

    // Notify desktop listener via bounded `spawn_blocking` and wake SSE streams outside locks.
    match res {
        Ok(Ok(PostWriteOutcome::Single(PostSingleOutcome::View {
            id,
            view,
            deduplicated,
            notify_id,
        }))) => {
            let listener_notified = match notify_id {
                Some(item_id) => {
                    notify_listener_async(
                        state.data_dir.clone(),
                        ShelfNotifyEvent::ItemStored {
                            item_id,
                            copied_live: false,
                        },
                    )
                    .await
                }
                None => false,
            };
            if notify_id.is_some() {
                state.wake_events();
            }
            (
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
                ),
                Some(id),
            )
        }
        Ok(Ok(PostWriteOutcome::Single(PostSingleOutcome::MinimalReceipt {
            id,
            kind,
            byte_size,
            replayed,
            notify_id,
        }))) => {
            let listener_notified = match notify_id {
                Some(item_id) => {
                    notify_listener_async(
                        state.data_dir.clone(),
                        ShelfNotifyEvent::ItemStored {
                            item_id,
                            copied_live: false,
                        },
                    )
                    .await
                }
                None => false,
            };
            if notify_id.is_some() {
                state.wake_events();
            }
            let mut body = json!({
                "item": {
                    "id": id.to_string(),
                    "short_id": short_id(id),
                    "kind": kind,
                    "byte_size": byte_size,
                },
                "stored": true,
                "listener_notified": listener_notified,
            });
            if replayed {
                body["deduplicated"] = json!(true);
            }
            (
                json_response(
                    if replayed {
                        StatusCode::OK
                    } else {
                        StatusCode::CREATED
                    },
                    &body,
                    &[],
                ),
                Some(id),
            )
        }
        Ok(Ok(PostWriteOutcome::Batch {
            entries,
            handful,
            notify_ids,
            first_id,
            all_deduplicated,
            had_conflict,
        })) => {
            let has_new = !notify_ids.is_empty();
            let listener_notified =
                notify_listeners_async(state.data_dir.clone(), notify_ids).await;
            if has_new {
                state.wake_events();
            }
            let status = if had_conflict {
                StatusCode::CONFLICT
            } else if all_deduplicated {
                StatusCode::OK
            } else {
                StatusCode::CREATED
            };
            let mut payload = json!({
                "count": entries.len(),
                "items": entries,
                "deduplicated": all_deduplicated,
                "listener_notified": listener_notified,
            });
            if let Some(handful_payload) = handful {
                payload["handful"] = handful_payload;
            }
            (json_response(status, &payload, &[]), first_id)
        }
        Ok(Ok(PostWriteOutcome::Single(PostSingleOutcome::IdempotencyConflict))) => (
            json_response(
                StatusCode::CONFLICT,
                &json!({
                    "error": "idempotency_conflict",
                    "message": "idempotency key was already used with a different clip payload"
                }),
                &[],
            ),
            None,
        ),
        Ok(Ok(PostWriteOutcome::Single(PostSingleOutcome::IdempotencyGone))) => (
            json_response(
                StatusCode::GONE,
                &json!({
                    "error": "clip_deleted",
                    "message": "clip previously created with this idempotency key has been deleted"
                }),
                &[],
            ),
            None,
        ),
        Ok(Ok(PostWriteOutcome::TokenRevoked)) => {
            (unauthorized("invalid or revoked device token"), None)
        }
        Ok(Ok(PostWriteOutcome::Single(PostSingleOutcome::Empty))) => {
            (bad_request("clip payload was empty or skipped"), None)
        }
        Ok(Err(err)) => (internal_error("post_clip", &err), None),
        Err(err) => (internal_error("post_clip_join", &err), None),
    }
}

fn ingest_one_clip(
    store: &mut ShelfStore,
    state: &InboxState,
    token: &InboxTokenRecord,
    can_read: bool,
    clip: ParsedClip,
) -> Result<PostSingleOutcome, shelf_store::StoreError> {
    let payload_digest_hex = hex_encode(&clip.digest());
    let submitted_bytes = clip
        .representations
        .first()
        .map_or(0, |r| r.bytes.len() as u64);

    // SQLite-persisted idempotency check (survives server restarts).
    if let Some(ref key) = clip.idempotency_key {
        match store.lookup_inbox_idempotency(&token.id, key, &payload_digest_hex)? {
            InboxIdempotencyLookup::Conflict => {
                return Ok(PostSingleOutcome::IdempotencyConflict);
            }
            InboxIdempotencyLookup::Match(entry) => {
                if !can_read {
                    return Ok(PostSingleOutcome::MinimalReceipt {
                        id: entry.item_id,
                        kind: entry.kind,
                        byte_size: entry.byte_size,
                        replayed: true,
                        notify_id: None,
                    });
                }
                let Some(item) = store.get_item(entry.item_id)? else {
                    return Ok(PostSingleOutcome::IdempotencyGone);
                };
                if item.deleted_at_ms.is_some() {
                    return Ok(PostSingleOutcome::IdempotencyGone);
                }
                let policy = phone_read_policy(store)?;
                let cutoff = recent_or_saved_cutoff(token, state.clock.now_unix_ms());
                let allowed_age = cutoff.is_none_or(|c| item.updated_at_ms >= c || item.is_saved);
                if !allowed_age
                    || !policy.can_read_item(
                        item.is_local_only,
                        item.source_app.as_ref().map(|a| a.bundle_id.as_str()),
                    )
                {
                    return Ok(PostSingleOutcome::MinimalReceipt {
                        id: entry.item_id,
                        kind: entry.kind,
                        byte_size: entry.byte_size,
                        replayed: true,
                        notify_id: None,
                    });
                }
                let views = build_item_views(
                    store,
                    &state.device_id,
                    std::slice::from_ref(&item),
                    Some(NOW_INLINE_TEXT_BYTES),
                    true,
                )?;
                let Some(view) = views.into_iter().next() else {
                    return Ok(PostSingleOutcome::IdempotencyGone);
                };
                return Ok(PostSingleOutcome::View {
                    id: item.id,
                    view: Box::new(view),
                    deduplicated: true,
                    notify_id: None,
                });
            }
            InboxIdempotencyLookup::Miss => {}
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
        title_override: clip.title,
        mark_saved: clip.save,
        force_local_only: false,
        bypass_privacy_policy: true,
        defer_thumbnail: false,
    };
    let pasteboard_items = [clip.representations];
    let outcome = ingest_clipboard_items_with_provenance(
        store,
        &pasteboard_items,
        Some(&source),
        &PrivacyPolicy::default(),
        &state.device_id,
        state.clock.as_ref(),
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
        return Ok(PostSingleOutcome::Empty);
    };
    let event_kind = if deduplicated {
        ClipEventKind::CopiedAgain
    } else {
        ClipEventKind::Copied
    };
    drop(store.record_event(&ClipEvent {
        at_ms: state.clock.now_unix_ms(),
        item_id: Some(item.id),
        kind: event_kind,
        app_bundle_id: Some(bundle_id),
        app_name: Some(token.name.clone()),
        detail: Some("inbox".to_owned()),
    }));
    if let Some(ref key) = clip.idempotency_key {
        store.record_inbox_idempotency(
            &token.id,
            key,
            &payload_digest_hex,
            item.id,
            item.kind,
            submitted_bytes,
            state.clock.as_ref(),
        )?;
    }

    // Write-only tokens and deductions matching blocked bundles never return pre-existing metadata.
    let policy = phone_read_policy(store)?;
    let readable = can_read
        && policy.can_read_item(
            item.is_local_only,
            item.source_app.as_ref().map(|a| a.bundle_id.as_str()),
        );
    if !readable {
        return Ok(PostSingleOutcome::MinimalReceipt {
            id: item.id,
            kind: item.kind,
            byte_size: submitted_bytes,
            replayed: false,
            notify_id: Some(item.id),
        });
    }

    let views = build_item_views(
        store,
        &state.device_id,
        std::slice::from_ref(&item),
        Some(NOW_INLINE_TEXT_BYTES),
        true,
    )?;
    let Some(view) = views.into_iter().next() else {
        return Ok(PostSingleOutcome::MinimalReceipt {
            id: item.id,
            kind: item.kind,
            byte_size: submitted_bytes,
            replayed: false,
            notify_id: Some(item.id),
        });
    };
    Ok(PostSingleOutcome::View {
        id: item.id,
        view: Box::new(view),
        deduplicated,
        notify_id: Some(item.id),
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "SSE handler takes connection permit, shutdown watch, and header state explicitly"
)]
async fn handle_events(
    state: Arc<InboxState>,
    token: InboxTokenRecord,
    raw_bearer: String,
    last_event_id_hdr: Option<String>,
    params: HashMap<String, String>,
    is_sse: Arc<AtomicBool>,
    conn_permit: Arc<Mutex<Option<OwnedSemaphorePermit>>>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Response<InboxBody> {
    let raw_cursor = last_event_id_hdr
        .as_deref()
        .or_else(|| params.get("after_seq").map(String::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let parsed_cursor: Option<i64> = match raw_cursor {
        Some(s) => match s.parse::<i64>() {
            Ok(n) if n >= 0 => Some(n),
            _ => return bad_request("Last-Event-ID / after_seq must be a non-negative integer"),
        },
        None => None,
    };

    let Ok(sse_permit) = Arc::clone(&state.sse_permits).try_acquire_owned() else {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({
                "error": "sse_limit_reached",
                "message": "too many concurrent event streams"
            }),
            &[],
        );
    };

    let init_state = Arc::clone(&state);
    let initial_seq_res = tokio::task::spawn_blocking(move || {
        let store = init_state
            .store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let latest = store.latest_event_seq()?;
        let purged = store.purged_before_seq()?;
        let (cursor, reset_to) = match parsed_cursor {
            Some(c) if c > 0 && purged > 0 && c < purged => (latest, Some(latest)),
            Some(c) => (c, None),
            None => (latest, None),
        };
        Ok::<(i64, Option<i64>), shelf_store::StoreError>((cursor, reset_to))
    })
    .await;

    let (mut cursor_seq, initial_reset_seq) = match initial_seq_res {
        Ok(Ok(pair)) => pair,
        Ok(Err(err)) => return internal_error("events_init", &err),
        Err(err) => return internal_error("events_init_join", &err),
    };

    // Promote this connection from the regular 32-slot pool into the dedicated 8-slot SSE pool.
    is_sse.store(true, Ordering::Release);
    drop(
        conn_permit
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take(),
    );

    let (tx, rx) = mpsc::channel::<Bytes>(SSE_CHANNEL_CAPACITY);
    let mut wake_rx = state.event_wake_tx.subscribe();
    let stream_state = Arc::clone(&state);

    tokio::spawn(async move {
        let _sse_permit = sse_permit;
        if !sse_send_bounded(
            &tx,
            &mut shutdown_rx,
            Bytes::from_static(b": connected\n\n"),
        )
        .await
        {
            return;
        }
        if let Some(current_seq) = initial_reset_seq
            && !sse_send_bounded(&tx, &mut shutdown_rx, format_sse_reset_frame(current_seq)).await
        {
            return;
        }
        let mut poll_tick = tokio::time::interval(SSE_POLL_INTERVAL);
        poll_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut heartbeat_tick = tokio::time::interval(SSE_HEARTBEAT_INTERVAL);
        heartbeat_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        heartbeat_tick.tick().await;

        loop {
            let poll_state = Arc::clone(&stream_state);
            let bearer_check = raw_bearer.clone();
            let batch_res = tokio::task::spawn_blocking(move || {
                let store = poll_state
                    .store
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let Some(fresh_tok) = store.verify_inbox_token(&bearer_check)? else {
                    return Ok::<Option<(Option<i64>, Vec<(i64, Bytes)>)>, shelf_store::StoreError>(
                        None,
                    );
                };
                if !fresh_tok.has_capability(InboxCapability::EventsSubscribe) {
                    return Ok(None);
                }
                let purged = store.purged_before_seq()?;
                if cursor_seq > 0 && purged > 0 && cursor_seq < purged {
                    let latest = store.latest_event_seq()?;
                    return Ok(Some((Some(latest), Vec::new())));
                }
                let events = store.events_after(cursor_seq, SSE_BATCH_LIMIT)?;
                if events.is_empty() {
                    return Ok(Some((None, Vec::new())));
                }
                let policy = phone_read_policy(&store)?;
                let cutoff = recent_or_saved_cutoff(&fresh_tok, poll_state.clock.now_unix_ms());
                let mut frames = Vec::with_capacity(events.len());
                for ev in events {
                    let seq = ev.seq;
                    if event_visible_to_token(&store, &fresh_tok, &ev, &policy, cutoff)? {
                        frames.push((seq, format_sse_frame(&ev)));
                    } else {
                        // Still advance cursor so filtered events are not re-read on every poll.
                        frames.push((seq, Bytes::new()));
                    }
                }
                Ok(Some((None, frames)))
            })
            .await;

            match batch_res {
                Ok(Ok(Some((Some(reset_seq), _)))) => {
                    cursor_seq = reset_seq;
                    if !sse_send_bounded(&tx, &mut shutdown_rx, format_sse_reset_frame(reset_seq))
                        .await
                    {
                        return;
                    }
                }
                Ok(Ok(Some((None, frames)))) => {
                    for (seq, chunk) in frames {
                        if seq > cursor_seq {
                            cursor_seq = seq;
                        }
                        if !chunk.is_empty()
                            && !sse_send_bounded(&tx, &mut shutdown_rx, chunk).await
                        {
                            return;
                        }
                    }
                }
                Ok(Ok(None)) | Ok(Err(_)) | Err(_) => {
                    // Token revoked, lost capability, or store failed: terminate stream immediately.
                    return;
                }
            }

            tokio::select! {
                _ = tx.closed() => return,
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        return;
                    }
                }
                _ = wake_rx.recv() => {}
                _ = poll_tick.tick() => {}
                _ = heartbeat_tick.tick() => {
                    let hb_state = Arc::clone(&stream_state);
                    let hb_bearer = raw_bearer.clone();
                    let still_valid = tokio::task::spawn_blocking(move || {
                        let store = hb_state
                            .store
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        matches!(
                            store.verify_inbox_token(&hb_bearer),
                            Ok(Some(tok)) if tok.has_capability(InboxCapability::EventsSubscribe)
                        )
                    })
                    .await
                    .unwrap_or(false);
                    if !still_valid {
                        return;
                    }
                    if !sse_send_bounded(
                        &tx,
                        &mut shutdown_rx,
                        Bytes::from_static(b": heartbeat\n\n"),
                    )
                    .await
                    {
                        return;
                    }
                }
            }
        }
    });

    // Ensure unused `token` binding is documented as checked before promoting stream.
    let _ = &token.id;

    let mut resp = Response::new(SseBody(rx).boxed());
    *resp.status_mut() = StatusCode::OK;
    apply_security_headers(resp.headers_mut(), false);
    resp.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream; charset=utf-8"),
    );
    resp.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    resp.headers_mut().insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    // Always close the underlying HTTP/1.1 connection when the SSE stream ends (e.g. token
    // revocation or shutdown) so clients immediately observe TCP EOF.
    resp.headers_mut()
        .insert(CONNECTION, HeaderValue::from_static("close"));
    resp
}

async fn sse_send_bounded(
    tx: &mpsc::Sender<Bytes>,
    shutdown_rx: &mut watch::Receiver<bool>,
    frame: Bytes,
) -> bool {
    tokio::select! {
        _changed = shutdown_rx.changed() => {
            false
        }
        res = timeout(SSE_SEND_TIMEOUT, tx.send(frame)) => {
            matches!(res, Ok(Ok(())))
        }
    }
}

fn format_sse_reset_frame(current_seq: i64) -> Bytes {
    let payload = json!({
        "reason": "lagged",
        "current_seq": current_seq,
    });
    Bytes::from(format!("event: reset\ndata: {payload}\n\n"))
}

fn event_visible_to_token(
    store: &ShelfStore,
    token: &InboxTokenRecord,
    ev: &DurableEvent,
    policy: &AgentPolicy,
    cutoff: Option<u64>,
) -> Result<bool, shelf_store::StoreError> {
    // Phones never see internal rows, local search misses, or desktop paste destinations.
    if ev.kind == EVENT_KIND_BEFORE_IMAGE
        || ev.kind == EVENT_KIND_SEARCH_MISS
        || ev.kind == EVENT_KIND_PASTED
    {
        return Ok(false);
    }
    if ev.kind == EVENT_KIND_HANDOFF {
        if !token.has_capability(InboxCapability::HandoffOffer) {
            return Ok(false);
        }
        let matches_device = ev.source.as_deref() == Some(token.name.as_str())
            || ev.actor_name.as_deref() == Some(token.name.as_str());
        if !matches_device {
            return Ok(false);
        }
    }
    let Some(item_id) = ev.item_id else {
        // Item-less triggers still respect the token's age cutoff.
        return Ok(cutoff.is_none_or(|c| ev.at_ms >= c));
    };
    let Some(item) = store.get_item(item_id)? else {
        // An erased item may have already been purged; enforce age cutoff on purged IDs too.
        return Ok(ev.kind == EVENT_KIND_ERASED && cutoff.is_none_or(|c| ev.at_ms >= c));
    };
    if item.deleted_at_ms.is_some() && ev.kind != EVENT_KIND_ERASED {
        return Ok(false);
    }
    let bundle = item.source_app.as_ref().map(|a| a.bundle_id.as_str());
    if !policy.can_read_item(item.is_local_only, bundle) {
        return Ok(false);
    }
    if ev.kind != EVENT_KIND_ERASED
        && let Some(c) = cutoff
        && item.updated_at_ms < c
        && !item.is_saved
    {
        return Ok(false);
    }
    Ok(true)
}

fn format_sse_frame(ev: &DurableEvent) -> Bytes {
    // Strictly metadata-only: never includes clip body text or raw `detail`.
    let event_name: String = ev
        .kind
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect();
    let event_name = if event_name.is_empty() {
        "event"
    } else {
        event_name.as_str()
    };
    let payload = json!({
        "seq": ev.seq,
        "event_id": ev.event_id,
        "at_ms": ev.at_ms,
        "item_id": ev.item_id.map(|id| id.to_string()),
        "kind": ev.kind,
        "source": ev.source,
        "actor_name": ev.actor_name,
        "device_id": ev.device_id,
    });
    let frame = format!("id: {}\nevent: {event_name}\ndata: {payload}\n\n", ev.seq);
    Bytes::from(frame)
}

#[derive(Debug, Deserialize)]
struct TriggerInput {
    action: String,
    #[serde(default)]
    item_id: Option<String>,
    #[serde(default)]
    detail: Option<String>,
}

async fn handle_trigger(
    req: Request<Incoming>,
    state: Arc<InboxState>,
    token: InboxTokenRecord,
    raw_bearer: String,
) -> (Response<InboxBody>, Option<ItemId>) {
    let body_bytes = match read_bounded_json_body(req).await {
        Ok(b) => b,
        Err(resp) => return (resp, None),
    };
    let input: TriggerInput = match serde_json::from_slice(&body_bytes) {
        Ok(v) => v,
        Err(e) => return (bad_request(&format!("invalid JSON body: {e}")), None),
    };
    let action = input.action.trim().to_ascii_lowercase();
    if !ALLOWED_TRIGGER_ACTIONS.contains(&action.as_str()) {
        return (
            bad_request(&format!(
                "invalid trigger action {action:?}; allowed actions: {}",
                ALLOWED_TRIGGER_ACTIONS.join(", ")
            )),
            None,
        );
    }
    let item_id = match input
        .item_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match ItemId::from_str(raw) {
            Ok(id) => Some(id),
            Err(_) => return (bad_request("invalid item_id UUID"), None),
        },
        None => None,
    };
    let detail = match input.detail {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else if trimmed.chars().count() > MAX_TRIGGER_DETAIL_CHARS
                || trimmed.chars().any(char::is_control)
            {
                return (
                    bad_request(&format!(
                        "detail must be at most {MAX_TRIGGER_DETAIL_CHARS} printable characters"
                    )),
                    None,
                );
            } else {
                Some(trimmed.to_owned())
            }
        }
        None => None,
    };

    let work_state = Arc::clone(&state);
    let action_for_store = action.clone();
    let res = tokio::task::spawn_blocking(move || {
        let store = work_state
            .store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(fresh_tok) = store.verify_inbox_token(&raw_bearer)? else {
            return Ok::<TriggerOutcome, shelf_store::StoreError>(TriggerOutcome::TokenRevoked);
        };
        if !fresh_tok.has_capability(InboxCapability::Trigger) {
            return Ok(TriggerOutcome::TokenRevoked);
        }
        if let Some(id) = item_id {
            let cutoff = recent_or_saved_cutoff(&fresh_tok, work_state.clock.now_unix_ms());
            if load_phone_visible_item(&store, id, cutoff)?.is_none() {
                return Ok(TriggerOutcome::ItemNotFound);
            }
        }
        let ev = store.record_trigger_event_with_detail(
            &action_for_store,
            item_id,
            Some(&token.name),
            detail.as_deref(),
            work_state.clock.as_ref(),
        )?;
        Ok(TriggerOutcome::Recorded(ev))
    })
    .await;

    match res {
        Ok(Ok(TriggerOutcome::Recorded(ev))) => {
            let listener_notified = notify_listener_async(
                state.data_dir.clone(),
                ShelfNotifyEvent::Trigger {
                    source: ev.source.clone().unwrap_or_else(|| action.clone()),
                    item_id: ev.item_id,
                    seq: ev.seq,
                    event_id: ev.event_id.clone(),
                },
            )
            .await;
            state.wake_events();
            (
                json_response(
                    StatusCode::CREATED,
                    &json!({
                        "seq": ev.seq,
                        "event_id": ev.event_id,
                        "action": action,
                        "item_id": ev.item_id.map(|id| id.to_string()),
                        "at_ms": ev.at_ms,
                        "listener_notified": listener_notified,
                    }),
                    &[],
                ),
                ev.item_id,
            )
        }
        Ok(Ok(TriggerOutcome::ItemNotFound)) => (not_found_json("clip not found"), item_id),
        Ok(Ok(TriggerOutcome::TokenRevoked)) => {
            (unauthorized("invalid or revoked device token"), None)
        }
        Ok(Err(err)) => (internal_error("trigger", &err), None),
        Err(err) => (internal_error("trigger_join", &err), None),
    }
}

enum TriggerOutcome {
    Recorded(DurableEvent),
    ItemNotFound,
    TokenRevoked,
}

#[derive(Debug, Deserialize)]
struct HandoffInput {
    item_id: String,
    to_device: String,
    #[serde(default)]
    ttl_secs: Option<u64>,
}

async fn handle_post_handoff(
    req: Request<Incoming>,
    state: Arc<InboxState>,
    token: InboxTokenRecord,
    raw_bearer: String,
) -> (Response<InboxBody>, Option<ItemId>) {
    let body_bytes = match read_bounded_json_body(req).await {
        Ok(b) => b,
        Err(resp) => return (resp, None),
    };
    let input: HandoffInput = match serde_json::from_slice(&body_bytes) {
        Ok(v) => v,
        Err(e) => return (bad_request(&format!("invalid JSON body: {e}")), None),
    };
    let Ok(item_id) = ItemId::from_str(input.item_id.trim()) else {
        return (bad_request("invalid item_id UUID"), None);
    };
    let to_device = match validate_token_name(&input.to_device) {
        Ok(v) => v,
        Err(msg) => return (bad_request(&format!("invalid to_device: {msg}")), None),
    };
    let ttl_secs = input.ttl_secs.unwrap_or(0);

    let work_state = Arc::clone(&state);
    let res = tokio::task::spawn_blocking(move || {
        let mut store = work_state
            .store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(fresh_tok) = store.verify_inbox_token(&raw_bearer)? else {
            return Ok::<HandoffOutcome, shelf_store::StoreError>(HandoffOutcome::TokenRevoked);
        };
        if !fresh_tok.has_capability(InboxCapability::HandoffOffer) {
            return Ok(HandoffOutcome::TokenRevoked);
        }
        let cutoff = recent_or_saved_cutoff(&fresh_tok, work_state.clock.now_unix_ms());
        if load_phone_visible_item(&store, item_id, cutoff)?.is_none() {
            return Ok(HandoffOutcome::ItemNotFound);
        }
        // Creates a target-owned offer only; never writes the host's live clipboard.
        let offer = store.create_handoff_offer(
            item_id,
            &token.name,
            &to_device,
            ttl_secs,
            work_state.clock.as_ref(),
        )?;
        Ok(HandoffOutcome::Created(offer))
    })
    .await;

    match res {
        Ok(Ok(HandoffOutcome::Created(offer))) => {
            state.wake_events();
            (
                json_response(StatusCode::CREATED, &json!(offer), &[]),
                Some(item_id),
            )
        }
        Ok(Ok(HandoffOutcome::ItemNotFound)) => (not_found_json("clip not found"), Some(item_id)),
        Ok(Ok(HandoffOutcome::TokenRevoked)) => {
            (unauthorized("invalid or revoked device token"), None)
        }
        Ok(Err(err)) => (internal_error("post_handoff", &err), None),
        Err(err) => (internal_error("post_handoff_join", &err), None),
    }
}

enum HandoffOutcome {
    Created(shelf_store::HandoffOfferRecord),
    ItemNotFound,
    TokenRevoked,
}

async fn handle_get_handoff(
    state: Arc<InboxState>,
    token: InboxTokenRecord,
    params: HashMap<String, String>,
) -> Response<InboxBody> {
    let to_device = params
        .get("to_device")
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let include_inactive = params
        .get("include_inactive")
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));

    let res = tokio::task::spawn_blocking(move || {
        let mut store = state
            .store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let offers = store.list_handoff_offers(
            to_device.as_deref(),
            include_inactive,
            state.clock.as_ref(),
        )?;
        let policy = phone_read_policy(&store)?;
        let cutoff = recent_or_saved_cutoff(&token, state.clock.now_unix_ms());
        let mut visible = Vec::with_capacity(offers.len());
        for offer in offers {
            if offer.to_device != token.name && offer.from_device != token.name {
                continue;
            }
            if item_visible_under_policy(&store, &policy, offer.item_id, cutoff)?.is_some() {
                visible.push(offer);
            }
        }
        Ok::<Vec<shelf_store::HandoffOfferRecord>, shelf_store::StoreError>(visible)
    })
    .await;

    match res {
        Ok(Ok(offers)) => json_response(
            StatusCode::OK,
            &json!({
                "count": offers.len(),
                "offers": offers,
            }),
            &[],
        ),
        Ok(Err(err)) => internal_error("get_handoff", &err),
        Err(err) => internal_error("get_handoff_join", &err),
    }
}

async fn read_bounded_json_body(req: Request<Incoming>) -> Result<Bytes, Response<InboxBody>> {
    let limited = Limited::new(req.into_body(), MAX_CONTROL_BODY_BYTES);
    let body = match timeout(BODY_READ_TIMEOUT, limited.collect()).await {
        Ok(Ok(collected)) => collected.to_bytes(),
        Ok(Err(err)) => {
            if err.downcast_ref::<LengthLimitError>().is_some() {
                return Err(json_response(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    &json!({
                        "error": "payload_too_large",
                        "message": format!("request body exceeds {MAX_CONTROL_BODY_BYTES} byte limit")
                    }),
                    &[],
                ));
            }
            return Err(bad_request(&format!("failed to read request body: {err}")));
        }
        Err(_) => {
            return Err(json_response(
                StatusCode::REQUEST_TIMEOUT,
                &json!({
                    "error": "request_timeout",
                    "message": "timed out reading request body"
                }),
                &[],
            ));
        }
    };
    if body.is_empty() {
        return Err(bad_request("request body must not be empty"));
    }
    Ok(body)
}

fn batch_idem_hash_prefix(batch_idem: &str) -> String {
    let hash = hash_bytes(batch_idem.as_bytes());
    let mut prefix = [0u8; 16];
    prefix.copy_from_slice(&hash.0[..16]);
    hex_encode(&prefix)
}

fn batch_receipt_idem_key(batch_idem: &str) -> String {
    format!("b:{}:receipt", batch_idem_hash_prefix(batch_idem))
}

fn batch_item_idem_key(batch_idem: &str, idx: usize) -> String {
    format!("b:{}:{idx}", batch_idem_hash_prefix(batch_idem))
}

fn batch_handful_idem_key(batch_idem: &str) -> String {
    format!("b:{}:handful", batch_idem_hash_prefix(batch_idem))
}

fn push_opt_str(buf: &mut Vec<u8>, opt: Option<&str>) {
    match opt {
        Some(s) => {
            buf.push(1);
            buf.extend_from_slice(&(s.len() as u64).to_le_bytes());
            buf.extend_from_slice(s.as_bytes());
        }
        None => buf.push(0),
    }
}

fn canonical_batch_digest(
    handful: bool,
    batch_title: Option<&str>,
    batch_save: bool,
    clips: &[ParsedClip],
) -> String {
    let mut buf = Vec::with_capacity(128 + clips.len() * 64);
    buf.extend_from_slice(b"shelf-batch-v1\0");
    buf.push(u8::from(handful));
    push_opt_str(&mut buf, batch_title);
    buf.push(u8::from(batch_save));
    buf.extend_from_slice(&(clips.len() as u64).to_le_bytes());
    for clip in clips {
        buf.extend_from_slice(&clip.digest());
        push_opt_str(&mut buf, clip.role.as_deref());
        push_opt_str(&mut buf, clip.title.as_deref());
        let url_bytes = clip
            .representations
            .iter()
            .find(|r| r.uti == SOURCE_URL_UTI)
            .map(|r| r.bytes.as_slice());
        match url_bytes {
            Some(u) => {
                buf.push(1);
                buf.extend_from_slice(&(u.len() as u64).to_le_bytes());
                buf.extend_from_slice(u);
            }
            None => buf.push(0),
        }
        buf.push(u8::from(clip.save));
        push_opt_str(&mut buf, clip.idempotency_key.as_deref());
    }
    hash_bytes(&buf).to_hex()
}

fn render_filtered_handful_summary(title: Option<&str>, members: &[HandfulMemberView]) -> String {
    let mut out = String::new();
    match title.map(str::trim).filter(|t| !t.is_empty()) {
        Some(t) => {
            out.push_str("Handful: ");
            out.push_str(t);
            out.push_str(&format!(" ({} items)\n", members.len()));
        }
        None => {
            out.push_str(&format!("Handful ({} items)\n", members.len()));
        }
    }
    for (idx, m) in members.iter().enumerate() {
        let tag = m
            .role
            .as_deref()
            .or_else(|| m.item.as_ref().map(|i| i.kind.as_str()))
            .unwrap_or("clip");
        out.push_str(&format!(
            "{}. [{}] {} ({})\n",
            idx + 1,
            tag,
            m.short_id,
            m.status
        ));
    }
    out
}

fn preview_from_summary(summary: &str) -> String {
    const MAX_PREVIEW_CHARS: usize = 200;
    let one_line = summary.split_whitespace().collect::<Vec<_>>().join(" ");
    one_line.chars().take(MAX_PREVIEW_CHARS).collect()
}

#[expect(
    clippy::too_many_arguments,
    reason = "batch replay takes store, state, token, read flag, manifest flag, receipt, batch key, and clips"
)]
fn build_batch_replay_outcome(
    store: &ShelfStore,
    state: &InboxState,
    token: &InboxTokenRecord,
    can_read: bool,
    handful: bool,
    receipt: shelf_store::InboxIdempotencyRecord,
    batch_idem: &str,
    clips: &[ParsedClip],
) -> Result<PostWriteOutcome, shelf_store::StoreError> {
    let policy = phone_read_policy(store)?;
    let cutoff = recent_or_saved_cutoff(token, state.clock.now_unix_ms());
    let mut entries = Vec::with_capacity(clips.len());
    let mut handful_json: Option<Value> = None;

    if handful {
        let handful_item = if can_read {
            item_visible_under_policy(store, &policy, receipt.item_id, cutoff)?
        } else {
            None
        };
        if let Some(hf_item) = handful_item {
            let mut hf_view_opt = build_item_views(
                store,
                &state.device_id,
                std::slice::from_ref(&hf_item),
                Some(NOW_INLINE_TEXT_BYTES),
                true,
            )?
            .into_iter()
            .next();
            let mut manifest_opt: Option<HandfulManifest> = None;
            if let Some(rep) = hf_item
                .representations
                .iter()
                .find(|r| r.uti == HANDFUL_UTI)
                && let Some((bytes, truncated)) =
                    store.content_prefix(hf_item.id, rep.blob_hash, MAX_HANDFUL_MANIFEST_BYTES)?
                && !truncated
            {
                manifest_opt = HandfulManifest::from_json_bytes(&bytes).ok();
            }

            if let Some(ref manifest) = manifest_opt {
                let mut filtered_views = Vec::with_capacity(manifest.members.len());
                for member in &manifest.members {
                    if let Some(member_item) =
                        item_visible_under_policy(store, &policy, member.item_id, cutoff)?
                        && let Some(member_view) = build_item_views(
                            store,
                            &state.device_id,
                            std::slice::from_ref(&member_item),
                            Some(NOW_INLINE_TEXT_BYTES),
                            true,
                        )?
                        .into_iter()
                        .next()
                    {
                        filtered_views.push(HandfulMemberView {
                            item_id: member.item_id.to_string(),
                            short_id: short_id(member.item_id),
                            role: member.role.clone(),
                            status: "ok",
                            item: None,
                        });
                        entries.push(json!({
                            "item": member_view,
                            "deduplicated": true,
                        }));
                    } else {
                        filtered_views.push(HandfulMemberView {
                            item_id: member.item_id.to_string(),
                            short_id: short_id(member.item_id),
                            role: member.role.clone(),
                            status: "unavailable",
                            item: None,
                        });
                        entries.push(json!({
                            "item": {
                                "id": member.item_id.to_string(),
                                "short_id": short_id(member.item_id),
                                "status": "unavailable",
                            },
                            "deduplicated": true,
                        }));
                    }
                }
                if let Some(ref mut view) = hf_view_opt {
                    let summary =
                        render_filtered_handful_summary(view.title.as_deref(), &filtered_views);
                    view.preview_text = preview_from_summary(&summary);
                    view.text = Some(summary);
                    view.truncated = false;
                }
            }
            let item_payload = match hf_view_opt {
                Some(view) => json!(view),
                None => json!({
                    "id": receipt.item_id.to_string(),
                    "short_id": short_id(receipt.item_id),
                    "kind": receipt.kind,
                    "byte_size": receipt.byte_size,
                }),
            };
            handful_json = Some(match manifest_opt {
                Some(manifest) => json!({
                    "item": item_payload,
                    "members": manifest.members,
                }),
                None => json!({
                    "item": item_payload,
                    "replayed": true,
                }),
            });
        } else {
            handful_json = Some(json!({
                "item": {
                    "id": receipt.item_id.to_string(),
                    "short_id": short_id(receipt.item_id),
                    "kind": receipt.kind,
                    "byte_size": receipt.byte_size,
                },
                "replayed": true,
            }));
        }
    }

    if entries.is_empty() {
        for (idx, clip) in clips.iter().enumerate() {
            let item_key = clip
                .idempotency_key
                .as_deref()
                .map(str::to_owned)
                .unwrap_or_else(|| batch_item_idem_key(batch_idem, idx));
            let digest_hex = hex_encode(&clip.digest());
            match store.lookup_inbox_idempotency(&token.id, &item_key, &digest_hex)? {
                InboxIdempotencyLookup::Match(entry) => {
                    let visible = if can_read {
                        item_visible_under_policy(store, &policy, entry.item_id, cutoff)?
                    } else {
                        None
                    };
                    if let Some(item) = visible
                        && let Some(view) = build_item_views(
                            store,
                            &state.device_id,
                            std::slice::from_ref(&item),
                            Some(NOW_INLINE_TEXT_BYTES),
                            true,
                        )?
                        .into_iter()
                        .next()
                    {
                        entries.push(json!({
                            "item": view,
                            "deduplicated": true,
                        }));
                    } else {
                        entries.push(json!({
                            "item": {
                                "id": entry.item_id.to_string(),
                                "short_id": short_id(entry.item_id),
                                "kind": entry.kind,
                                "byte_size": entry.byte_size,
                            },
                            "deduplicated": true,
                        }));
                    }
                }
                InboxIdempotencyLookup::Miss | InboxIdempotencyLookup::Conflict => {
                    entries.push(json!({
                        "status": "unavailable",
                        "deduplicated": true,
                    }));
                }
            }
        }
    }

    Ok(PostWriteOutcome::Batch {
        entries,
        handful: handful_json,
        notify_ids: Vec::new(),
        first_id: Some(receipt.item_id),
        all_deduplicated: true,
        had_conflict: false,
    })
}

enum ClipSubmission {
    Single(ParsedClip),
    Batch {
        clips: Vec<ParsedClip>,
        handful: bool,
        title: Option<String>,
        save: bool,
        idempotency_key: Option<String>,
    },
}

struct ParsedClip {
    representations: Vec<RawRepresentation>,
    title: Option<String>,
    save: bool,
    role: Option<String>,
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

fn parse_clip_submission(
    raw_content_type: &str,
    media_type: &str,
    body: &[u8],
    header_title: Option<String>,
    header_url: Option<String>,
    header_save: bool,
    header_idem: Option<String>,
) -> Result<ClipSubmission, (StatusCode, String)> {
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
            Ok(ClipSubmission::Single(ParsedClip {
                representations: reps,
                title,
                save: header_save,
                role: None,
                idempotency_key: idem,
            }))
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
            Ok(ClipSubmission::Single(ParsedClip {
                representations: reps,
                title,
                save: header_save,
                role: None,
                idempotency_key: idem,
            }))
        }
        "multipart/form-data" => {
            let boundary = extract_multipart_boundary(raw_content_type)?;
            let clip = parse_multipart_clip(
                &boundary,
                body,
                header_title,
                header_url,
                header_save,
                header_idem,
            )?;
            Ok(ClipSubmission::Single(clip))
        }
        "application/json" => {
            let input: JsonClipInput = serde_json::from_slice(body)
                .map_err(|e| (StatusCode::BAD_REQUEST, format!("invalid JSON body: {e}")))?;
            if let Some(batch) = input.items {
                if input.text.is_some() || input.base64.is_some() {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        "provide either top-level items[] batch or text/base64, not both"
                            .to_owned(),
                    ));
                }
                if batch.is_empty() {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        "items batch must contain at least one clip".to_owned(),
                    ));
                }
                let max_items = if input.handful {
                    MAX_BATCH_ITEMS.min(MAX_HANDFUL_MEMBERS)
                } else {
                    MAX_BATCH_ITEMS
                };
                if batch.len() > max_items {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        format!("items batch exceeds maximum of {max_items} clips"),
                    ));
                }
                let batch_title = if input.handful {
                    clean_optional_title(input.title.or(header_title))?
                } else {
                    None
                };
                let batch_idem = clean_optional_idempotency(input.idempotency_key.or(header_idem))?;
                let batch_save = input.save || header_save;
                let mut parsed = Vec::with_capacity(batch.len());
                let mut seen_item_idems: HashSet<String> = HashSet::with_capacity(batch.len());
                for item in batch {
                    if item.items.is_some() {
                        return Err((
                            StatusCode::BAD_REQUEST,
                            "nested items[] batches are not allowed".to_owned(),
                        ));
                    }
                    if item.handful {
                        return Err((
                            StatusCode::BAD_REQUEST,
                            "nested handful flags are not allowed".to_owned(),
                        ));
                    }
                    let parsed_item = parse_json_clip_item(item, None, None, batch_save, None)?;
                    if let Some(ref item_key) = parsed_item.idempotency_key
                        && !seen_item_idems.insert(item_key.clone())
                    {
                        return Err((
                            StatusCode::BAD_REQUEST,
                            format!("duplicate idempotency_key {item_key:?} within batch"),
                        ));
                    }
                    parsed.push(parsed_item);
                }
                return Ok(ClipSubmission::Batch {
                    clips: parsed,
                    handful: input.handful,
                    title: batch_title,
                    save: batch_save,
                    idempotency_key: batch_idem,
                });
            }
            if input.handful {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "handful requires an items[] batch".to_owned(),
                ));
            }
            Ok(ClipSubmission::Single(parse_json_clip_item(
                input,
                header_title,
                header_url,
                header_save,
                header_idem,
            )?))
        }
        other => Err((
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            format!("unsupported Content-Type: {other}"),
        )),
    }
}

fn parse_json_clip_item(
    input: JsonClipInput,
    header_title: Option<String>,
    header_url: Option<String>,
    header_save: bool,
    header_idem: Option<String>,
) -> Result<ParsedClip, (StatusCode, String)> {
    let title = clean_optional_title(input.title.or(header_title))?;
    let url = clean_optional_url(input.url.or(header_url))?;
    let idem = clean_optional_idempotency(input.idempotency_key.or(header_idem))?;
    let role = input
        .role
        .as_deref()
        .map(validate_handful_role)
        .transpose()
        .map_err(|msg| (StatusCode::BAD_REQUEST, msg))?;
    let save = input.save || header_save;
    let mut reps = match (input.text, input.base64) {
        (Some(text), None) => {
            if text.is_empty() {
                return Err((StatusCode::BAD_REQUEST, "text must not be empty".to_owned()));
            }
            if text.len() > MAX_TEXT_BODY_BYTES {
                return Err((
                    StatusCode::PAYLOAD_TOO_LARGE,
                    format!("text exceeds {MAX_TEXT_BODY_BYTES} byte limit"),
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
        role,
        idempotency_key: idem,
    })
}

/// Splits an RFC-2045/2046 semicolon-delimited header value into `(name, raw_value)`
/// parameters while respecting double-quoted strings and backslash escapes.
fn split_header_params(input: &str) -> Vec<(&str, String)> {
    let bytes = input.as_bytes();
    let mut segments: Vec<&str> = Vec::new();
    let mut start = 0usize;
    let mut in_quotes = false;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_quotes && b == b'\\' {
            escaped = true;
            continue;
        }
        if b == b'"' {
            in_quotes = !in_quotes;
        } else if b == b';' && !in_quotes {
            segments.push(&input[start..i]);
            start = i + 1;
        }
    }
    segments.push(&input[start..]);

    let mut out = Vec::new();
    for seg in segments.into_iter().skip(1) {
        let Some((pk, pv)) = seg.split_once('=') else {
            continue;
        };
        let key = pk.trim();
        let val = pv.trim();
        let unquoted = if val.starts_with('"') {
            if val.len() < 2 || !val.ends_with('"') {
                // Unbalanced quote: preserve raw slice so validators reject it explicitly.
                val.to_owned()
            } else {
                let inner = &val[1..val.len() - 1];
                let mut decoded = String::with_capacity(inner.len());
                let mut esc = false;
                let mut valid = true;
                for ch in inner.chars() {
                    if esc {
                        decoded.push(ch);
                        esc = false;
                    } else if ch == '\\' {
                        esc = true;
                    } else if ch == '"' {
                        valid = false;
                        break;
                    } else {
                        decoded.push(ch);
                    }
                }
                if !valid || esc {
                    val.to_owned()
                } else {
                    decoded
                }
            }
        } else {
            val.to_owned()
        };
        out.push((key, unquoted));
    }
    out
}

fn extract_multipart_boundary(content_type: &str) -> Result<String, (StatusCode, String)> {
    // Re-scan raw parameter segment so we enforce balanced quotes strictly on `boundary`.
    let bytes = content_type.as_bytes();
    let mut start = 0usize;
    let mut in_quotes = false;
    let mut escaped = false;
    let mut segments = Vec::new();
    for (i, &b) in bytes.iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_quotes && b == b'\\' {
            escaped = true;
            continue;
        }
        if b == b'"' {
            in_quotes = !in_quotes;
        } else if b == b';' && !in_quotes {
            segments.push(&content_type[start..i]);
            start = i + 1;
        }
    }
    segments.push(&content_type[start..]);

    for param in segments.into_iter().skip(1) {
        let Some((k, v)) = param.split_once('=') else {
            continue;
        };
        if !k.trim().eq_ignore_ascii_case("boundary") {
            continue;
        }
        let val = v.trim();
        let unquoted = if val.starts_with('"') {
            let Some(inner) = val.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "unbalanced quotes in multipart/form-data boundary parameter".to_owned(),
                ));
            };
            if inner.is_empty()
                || inner.len() > 200
                || inner.ends_with(' ')
                || inner
                    .bytes()
                    .any(|b| b == b'"' || !(0x20..=0x7E).contains(&b))
            {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "invalid multipart/form-data boundary parameter".to_owned(),
                ));
            }
            inner
        } else {
            if val.is_empty()
                || val.len() > 200
                || val
                    .bytes()
                    .any(|b| b == b'"' || !(0x21..=0x7E).contains(&b))
            {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "invalid multipart/form-data boundary parameter".to_owned(),
                ));
            }
            val
        };
        return Ok(unquoted.to_owned());
    }
    Err((
        StatusCode::BAD_REQUEST,
        "multipart/form-data Content-Type is missing boundary parameter".to_owned(),
    ))
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Consumes optional RFC-2046 transport padding (`SP` / `HTAB`) followed by CRLF or LF.
fn consume_boundary_eol(body: &[u8], pos: usize) -> Option<(usize, bool)> {
    let mut i = pos;
    if body[i..].starts_with(b"--") {
        return Some((i + 2, true));
    }
    while i < body.len() && matches!(body[i], b' ' | b'\t') {
        i += 1;
    }
    if body[i..].starts_with(b"\r\n") {
        Some((i + 2, false))
    } else if body[i..].starts_with(b"\n") {
        Some((i + 1, false))
    } else {
        None
    }
}

/// Finds the next RFC-2046 line-anchored delimiter (`\r\n--<boundary>` or `\n--<boundary>`)
/// followed by `--` or optional LWSP + EOL. Never matches mid-line occurrences inside part data.
fn find_next_line_boundary(body: &[u8], start: usize, delim: &[u8]) -> Option<(usize, usize)> {
    let mut pos = start;
    while pos < body.len() {
        let nl_rel = body[pos..].iter().position(|&b| b == b'\n')?;
        let nl_abs = pos + nl_rel;
        let line_end = if nl_abs > start && body[nl_abs - 1] == b'\r' {
            nl_abs - 1
        } else {
            nl_abs
        };
        let after_nl = nl_abs + 1;
        if body[after_nl..].starts_with(delim) {
            let after_delim = after_nl + delim.len();
            if consume_boundary_eol(body, after_delim).is_some() {
                return Some((line_end, after_delim));
            }
        }
        pos = after_nl;
    }
    None
}

fn find_header_separator(part_bytes: &[u8]) -> Option<(usize, usize)> {
    let scan_len = part_bytes.len().min(MAX_MULTIPART_HEADER_BYTES);
    let prefix = &part_bytes[..scan_len];
    let crlf = find_bytes(prefix, b"\r\n\r\n").map(|p| (p, 4));
    let lf = find_bytes(prefix, b"\n\n").map(|p| (p, 2));
    match (crlf, lf) {
        (Some(a), Some(b)) => Some(if a.0 <= b.0 { a } else { b }),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn parse_disposition_name(headers: &str) -> Option<String> {
    for line in headers.lines() {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        if !k.trim().eq_ignore_ascii_case("content-disposition") {
            continue;
        }
        for (pk, pv) in split_header_params(v) {
            if pk.eq_ignore_ascii_case("name") {
                return Some(pv);
            }
        }
    }
    None
}

fn parse_part_content_type(headers: &str) -> Option<String> {
    for line in headers.lines() {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        if k.trim().eq_ignore_ascii_case("content-type") {
            return Some(
                v.split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase(),
            );
        }
    }
    None
}

fn sniff_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"\xFF\xD8\xFF") {
        Some("image/jpeg")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else {
        None
    }
}

fn parse_multipart_clip(
    boundary: &str,
    body: &[u8],
    header_title: Option<String>,
    header_url: Option<String>,
    header_save: bool,
    header_idem: Option<String>,
) -> Result<ParsedClip, (StatusCode, String)> {
    let delim = format!("--{boundary}").into_bytes();
    if !body.starts_with(&delim) {
        return Err((
            StatusCode::BAD_REQUEST,
            "malformed multipart/form-data body (missing start boundary at offset 0)".to_owned(),
        ));
    }
    let mut cursor = delim.len();

    let mut title_field: Option<String> = None;
    let mut text_field: Option<String> = None;
    let mut url_field: Option<String> = None;
    let mut save_field = false;
    let mut idem_field: Option<String> = None;
    let mut media_part: Option<(String, Vec<u8>)> = None;
    let mut parts_seen = 0usize;

    loop {
        let Some((next_cursor, is_final)) = consume_boundary_eol(body, cursor) else {
            return Err((
                StatusCode::BAD_REQUEST,
                "malformed multipart/form-data boundary terminator".to_owned(),
            ));
        };
        if is_final {
            break;
        }
        cursor = next_cursor;

        let (part_end, after_delim) =
            find_next_line_boundary(body, cursor, &delim).ok_or_else(|| {
                (
                    StatusCode::BAD_REQUEST,
                    "malformed multipart/form-data body (unterminated part)".to_owned(),
                )
            })?;
        let part_bytes = &body[cursor..part_end];
        cursor = after_delim;

        parts_seen += 1;
        if parts_seen > MAX_MULTIPART_PARTS {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("multipart body exceeds {MAX_MULTIPART_PARTS} parts"),
            ));
        }

        let Some((sep_pos, sep_len)) = find_header_separator(part_bytes) else {
            return Err((
                StatusCode::BAD_REQUEST,
                "malformed multipart part (missing header separator)".to_owned(),
            ));
        };
        let hdr_bytes = &part_bytes[..sep_pos];
        let content = &part_bytes[sep_pos + sep_len..];

        let hdr_str = std::str::from_utf8(hdr_bytes).map_err(|_| {
            (
                StatusCode::BAD_REQUEST,
                "multipart part headers must be valid UTF-8".to_owned(),
            )
        })?;
        let Some(field_name) = parse_disposition_name(hdr_str) else {
            continue;
        };

        match field_name.as_str() {
            "media" => {
                if media_part.is_some() {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        "only one media part is allowed per multipart upload".to_owned(),
                    ));
                }
                if content.is_empty() {
                    continue;
                }
                if content.len() > MAX_MEDIA_BODY_BYTES {
                    return Err((
                        StatusCode::PAYLOAD_TOO_LARGE,
                        format!("media exceeds {MAX_MEDIA_BODY_BYTES} byte limit"),
                    ));
                }
                let declared = parse_part_content_type(hdr_str).unwrap_or_default();
                let resolved_mime = match declared.as_str() {
                    "image/png" | "image/jpeg" | "image/webp" | "image/gif" => {
                        if !matches_image_magic(&declared, content) {
                            return Err((
                                StatusCode::BAD_REQUEST,
                                format!("media bytes do not match declared {declared} header"),
                            ));
                        }
                        declared
                    }
                    "" | "application/octet-stream" => sniff_image_mime(content)
                        .ok_or_else(|| {
                            (
                                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                                "unsupported or unrecognised media image format".to_owned(),
                            )
                        })?
                        .to_owned(),
                    other => {
                        return Err((
                            StatusCode::UNSUPPORTED_MEDIA_TYPE,
                            format!("unsupported media Content-Type {other:?}"),
                        ));
                    }
                };
                media_part = Some((resolved_mime, content.to_vec()));
            }
            "title" | "text" | "url" | "save" | "idempotency_key" => {
                if content.len() > MAX_MULTIPART_FIELD_BYTES {
                    return Err((
                        StatusCode::PAYLOAD_TOO_LARGE,
                        format!(
                            "multipart field {field_name:?} exceeds {MAX_MULTIPART_FIELD_BYTES} bytes"
                        ),
                    ));
                }
                let val = std::str::from_utf8(content).map_err(|_| {
                    (
                        StatusCode::BAD_REQUEST,
                        format!("multipart field {field_name:?} must be valid UTF-8"),
                    )
                })?;
                match field_name.as_str() {
                    "title" => title_field = Some(val.to_owned()),
                    "text" => text_field = Some(val.to_owned()),
                    "url" => url_field = Some(val.to_owned()),
                    "idempotency_key" => idem_field = Some(val.to_owned()),
                    "save" => {
                        let t = val.trim();
                        save_field = t == "1"
                            || t.eq_ignore_ascii_case("true")
                            || t.eq_ignore_ascii_case("yes")
                            || t.eq_ignore_ascii_case("on");
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    let url = clean_optional_url(url_field.or(header_url))?;
    let idem = clean_optional_idempotency(idem_field.or(header_idem))?;
    let save = save_field || header_save;
    let raw_title = title_field.or(header_title);

    if let Some((mime, bytes)) = media_part {
        let fallback_title = if raw_title.as_deref().is_none_or(|t| t.trim().is_empty()) {
            text_field.as_deref().and_then(|t| {
                let first_line: String = t
                    .trim()
                    .lines()
                    .next()
                    .unwrap_or("")
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(MAX_TITLE_CHARS)
                    .collect();
                (!first_line.is_empty()).then_some(first_line)
            })
        } else {
            None
        };
        let title = clean_optional_title(fallback_title.or(raw_title))?;
        let uti = mime_to_uti(&mime).ok_or_else(|| {
            (
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                format!("unsupported image type: {mime}"),
            )
        })?;
        let mut reps = vec![RawRepresentation {
            uti: uti.to_owned(),
            bytes,
        }];
        if let Some(u) = url {
            reps.push(RawRepresentation {
                uti: SOURCE_URL_UTI.to_owned(),
                bytes: u.into_bytes(),
            });
        }
        return Ok(ParsedClip {
            representations: reps,
            title,
            save,
            role: None,
            idempotency_key: idem,
        });
    }

    let title = clean_optional_title(raw_title)?;
    let mut combined = text_field.unwrap_or_default().trim().to_owned();
    if let Some(ref u) = url
        && (combined.is_empty() || !combined.contains(u.as_str()))
    {
        if combined.is_empty() {
            combined = u.clone();
        } else {
            combined.push('\n');
            combined.push_str(u);
        }
    }
    if combined.is_empty()
        && let Some(ref t) = title
    {
        combined = t.clone();
    }
    if combined.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "multipart upload contained neither media nor text/url".to_owned(),
        ));
    }
    let mut reps = vec![RawRepresentation {
        uti: PLAIN_TEXT.to_owned(),
        bytes: combined.into_bytes(),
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
        save,
        role: None,
        idempotency_key: idem,
    })
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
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

fn item_visible_under_policy(
    store: &ShelfStore,
    policy: &AgentPolicy,
    id: ItemId,
    cutoff_ms: Option<u64>,
) -> Result<Option<ClipItem>, shelf_store::StoreError> {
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
    if let Some(c) = cutoff_ms
        && item.updated_at_ms < c
        && !item.is_saved
    {
        return Ok(None);
    }
    Ok(Some(item))
}

fn load_phone_visible_item(
    store: &ShelfStore,
    id: ItemId,
    cutoff_ms: Option<u64>,
) -> Result<Option<ClipItem>, shelf_store::StoreError> {
    let policy = phone_read_policy(store)?;
    item_visible_under_policy(store, &policy, id, cutoff_ms)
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
struct ActorView {
    kind: ActorKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
}

#[derive(Debug, Serialize)]
struct HandfulMemberView {
    item_id: String,
    short_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<String>,
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    item: Option<InboxItemView>,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    actor: Option<ActorView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    from_device: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    match_source: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    score: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    handful_members: Option<Vec<HandfulMemberView>>,
}

fn expand_handful_members(
    store: &ShelfStore,
    local_device_id: &DeviceId,
    item: &ClipItem,
    policy: &AgentPolicy,
    cutoff_ms: Option<u64>,
) -> Result<Option<Vec<HandfulMemberView>>, shelf_store::StoreError> {
    let Some(rep) = item.representations.iter().find(|r| r.uti == HANDFUL_UTI) else {
        return Ok(None);
    };
    let Some((bytes, truncated)) =
        store.content_prefix(item.id, rep.blob_hash, MAX_HANDFUL_MANIFEST_BYTES)?
    else {
        return Ok(None);
    };
    if truncated {
        return Ok(None);
    }
    let Ok(manifest) = HandfulManifest::from_json_bytes(&bytes) else {
        return Ok(None);
    };

    enum MemberState {
        Missing,
        OutsideWindow,
        Allowed(usize),
    }

    let mut allowed_items: Vec<ClipItem> = Vec::with_capacity(manifest.members.len());
    let mut states: Vec<(&HandfulMember, MemberState)> = Vec::with_capacity(manifest.members.len());

    for member in &manifest.members {
        let Some(member_item) = store.get_item(member.item_id)? else {
            states.push((member, MemberState::Missing));
            continue;
        };
        if member_item.deleted_at_ms.is_some()
            || !policy.can_read_item(
                member_item.is_local_only,
                member_item
                    .source_app
                    .as_ref()
                    .map(|a| a.bundle_id.as_str()),
            )
        {
            states.push((member, MemberState::Missing));
            continue;
        }
        if let Some(c) = cutoff_ms
            && member_item.updated_at_ms < c
            && !member_item.is_saved
        {
            states.push((member, MemberState::OutsideWindow));
            continue;
        }
        let idx = allowed_items.len();
        allowed_items.push(member_item);
        states.push((member, MemberState::Allowed(idx)));
    }

    let mut views: Vec<Option<InboxItemView>> =
        build_item_views(store, local_device_id, &allowed_items, None, false)?
            .into_iter()
            .map(Some)
            .collect();

    let mut out = Vec::with_capacity(states.len());
    for (member, state) in states {
        match state {
            MemberState::Missing => out.push(HandfulMemberView {
                item_id: member.item_id.to_string(),
                short_id: short_id(member.item_id),
                role: member.role.clone(),
                status: "missing",
                item: None,
            }),
            MemberState::OutsideWindow => out.push(HandfulMemberView {
                item_id: member.item_id.to_string(),
                short_id: short_id(member.item_id),
                role: member.role.clone(),
                status: "outside_window",
                item: None,
            }),
            MemberState::Allowed(idx) => {
                let item_view = views.get_mut(idx).and_then(Option::take);
                out.push(HandfulMemberView {
                    item_id: member.item_id.to_string(),
                    short_id: short_id(member.item_id),
                    role: member.role.clone(),
                    status: "ok",
                    item: item_view,
                });
            }
        }
    }
    Ok(Some(out))
}

fn build_item_views(
    store: &ShelfStore,
    local_device_id: &DeviceId,
    items: &[ClipItem],
    inline_text_cap: Option<usize>,
    include_source_url: bool,
) -> Result<Vec<InboxItemView>, shelf_store::StoreError> {
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<ItemId> = items.iter().map(|i| i.id).collect();
    let provs = store.get_item_provenances(&ids)?;
    let peer_names: HashMap<String, String> = store
        .list_sync_peers(true)?
        .into_iter()
        .map(|p| (p.endpoint_id, p.name))
        .collect();

    let mut out = Vec::with_capacity(items.len());
    for item in items {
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
        let (actor_opt, _, received) = provs
            .get(&item.id)
            .map(|(a, p, r)| (a.as_ref(), p.as_ref(), *r))
            .unwrap_or((None, None, false));
        let actor = actor_opt.map(|a| ActorView {
            kind: a.kind,
            name: a.name.clone(),
        });
        let from_device = if received || item.origin_device != *local_device_id {
            let dev_key = item.origin_device.as_str();
            Some(
                peer_names
                    .get(dev_key)
                    .cloned()
                    .unwrap_or_else(|| dev_key.to_owned()),
            )
        } else {
            None
        };
        out.push(InboxItemView {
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
            actor,
            from_device,
            match_source: None,
            score: None,
            handful_members: None,
        });
    }
    Ok(out)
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
) -> Response<InboxBody> {
    let mut resp = Response::new(full_body(Bytes::from_static(bytes)));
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
) -> Response<InboxBody> {
    let bytes = serde_json::to_vec(payload).unwrap_or_else(|_| b"{}".to_vec());
    let mut resp = Response::new(full_body(bytes));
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
) -> Response<InboxBody> {
    let mut resp = Response::new(full_body(Bytes::new()));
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

fn unauthorized(msg: &str) -> Response<InboxBody> {
    json_response(
        StatusCode::UNAUTHORIZED,
        &json!({ "error": "unauthorized", "message": msg }),
        &[(
            WWW_AUTHENTICATE,
            HeaderValue::from_static("Bearer realm=\"shelf-inbox\""),
        )],
    )
}

fn forbidden(token: &InboxTokenRecord, msg: &str) -> Response<InboxBody> {
    json_response(
        StatusCode::FORBIDDEN,
        &json!({
            "error": "forbidden",
            "message": msg,
            "device": token.name,
            "scope": token.scope,
            "capabilities": token.effective_capabilities(),
        }),
        &[],
    )
}

fn bad_request(msg: &str) -> Response<InboxBody> {
    json_response(
        StatusCode::BAD_REQUEST,
        &json!({ "error": "bad_request", "message": msg }),
        &[],
    )
}

fn not_found_json(msg: &str) -> Response<InboxBody> {
    json_response(
        StatusCode::NOT_FOUND,
        &json!({ "error": "not_found", "message": msg }),
        &[],
    )
}

fn internal_error(context: &str, err: &dyn std::fmt::Display) -> Response<InboxBody> {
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
    use shelf_store::{embed_input_for_item, embed_text_hash, quantise_int8};
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::thread;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    async fn spawn_test_server(
        dir: &Path,
        clock: Arc<FakeClock>,
    ) -> (SocketAddr, watch::Sender<bool>, tokio::task::JoinHandle<()>) {
        spawn_test_server_with_sense(dir, clock, None).await
    }

    async fn spawn_test_server_with_sense(
        dir: &Path,
        clock: Arc<FakeClock>,
        sense_sock: Option<PathBuf>,
    ) -> (SocketAddr, watch::Sender<bool>, tokio::task::JoinHandle<()>) {
        let store =
            ShelfStore::open(&StoreConfig::new(dir.to_path_buf()), DeviceId::new("box")).unwrap();
        let mut state = InboxState::new(store, dir.to_path_buf(), DeviceId::new("box"), clock);
        if let Some(sock) = sense_sock {
            state = state.with_sense_socket(sock);
        }
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = watch::channel(false);
        let handle = tokio::spawn(serve_inbox(listener, Arc::new(state), rx));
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

    async fn open_sse(
        addr: SocketAddr,
        path: &str,
        token: &str,
        last_event_id: Option<&str>,
    ) -> (u16, HashMap<String, String>, TcpStream, Vec<u8>) {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let mut req = format!(
            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAccept: text/event-stream\r\nAuthorization: Bearer {token}\r\n"
        );
        if let Some(id) = last_event_id {
            req.push_str(&format!("Last-Event-ID: {id}\r\n"));
        }
        req.push_str("\r\n");
        stream.write_all(req.as_bytes()).await.unwrap();

        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let split = loop {
            let n = timeout(Duration::from_secs(3), stream.read(&mut tmp))
                .await
                .expect("SSE headers timed out")
                .unwrap();
            assert!(n > 0, "SSE closed before headers");
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
        };
        let head = std::str::from_utf8(&buf[..split]).unwrap();
        let remainder = buf[split + 4..].to_vec();
        let mut lines = head.lines();
        let status: u16 = lines
            .next()
            .unwrap()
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
        (status, headers, stream, remainder)
    }

    async fn read_sse_until(
        stream: &mut TcpStream,
        acc: &mut Vec<u8>,
        needle: &str,
        wait: Duration,
    ) -> String {
        let deadline = tokio::time::Instant::now() + wait;
        let mut tmp = [0u8; 4096];
        loop {
            let s = String::from_utf8_lossy(acc).into_owned();
            if s.contains(needle) {
                return s;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for {needle:?}; got:\n{s}"
            );
            let n = timeout(remaining, stream.read(&mut tmp))
                .await
                .unwrap_or_else(|_| panic!("timed out waiting for {needle:?}; got:\n{s}"))
                .unwrap();
            assert!(n > 0, "SSE stream closed before {needle:?}; got:\n{s}");
            acc.extend_from_slice(&tmp[..n]);
        }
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

    fn unit_vec(dim: usize, hot: usize) -> Vec<f32> {
        let mut v = vec![0.0f32; dim];
        v[hot] = 1.0;
        v
    }

    fn blend_vec(dim: usize, a: usize, wa: f32, b: usize, wb: f32) -> Vec<f32> {
        let mut v = vec![0.0f32; dim];
        v[a] = wa;
        v[b] = wb;
        v
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "test owns and joins the mock sense.sock listener thread"
    )]
    fn spawn_mock_sense(
        sock_path: &Path,
        model_name: &str,
        model_version: &str,
        vec: Vec<f32>,
        requests: usize,
    ) -> thread::JoinHandle<()> {
        let listener = UnixListener::bind(sock_path).unwrap();
        let model_name = model_name.to_owned();
        let model_version = model_version.to_owned();
        thread::spawn(move || {
            for _ in 0..requests {
                let (mut stream, _) = listener.accept().unwrap();
                let mut req_line = String::new();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                reader.read_line(&mut req_line).unwrap();
                let resp = json!({
                    "ok": true,
                    "model_name": model_name,
                    "model_version": model_version,
                    "dim": vec.len(),
                    "vec": vec,
                });
                let mut out = serde_json::to_vec(&resp).unwrap();
                out.push(b'\n');
                stream.write_all(&out).unwrap();
                stream.flush().unwrap();
            }
        })
    }

    fn store_text(
        store: &mut ShelfStore,
        clock: &FakeClock,
        text: &str,
        saved: bool,
        local_only: bool,
        bundle_id: Option<&str>,
    ) -> ItemId {
        let src = bundle_id.map(|b| IngestSourceApp {
            bundle_id: b.to_owned(),
            name: b.to_owned(),
            accent_argb: None,
            icon_png: None,
        });
        let res = ingest_clipboard_items_with_provenance(
            store,
            &[vec![RawRepresentation {
                uti: PLAIN_TEXT.to_owned(),
                bytes: text.as_bytes().to_vec(),
            }]],
            src.as_ref(),
            &PrivacyPolicy::default(),
            &DeviceId::new("box"),
            clock,
            &IngestMeta {
                options: &IngestOptions {
                    mark_saved: saved,
                    force_local_only: local_only,
                    bypass_privacy_policy: true,
                    ..Default::default()
                },
                actor: None,
                provenance: None,
            },
        )
        .unwrap();
        let IngestOutcome::Stored { item, .. } = res else {
            panic!("expected stored item");
        };
        item.id
    }

    fn index_item(
        store: &mut ShelfStore,
        item_id: ItemId,
        model: &str,
        version: &str,
        vec: &[f32],
        ts: u64,
    ) {
        let item = store.get_item(item_id).unwrap().unwrap();
        let embed_input = embed_input_for_item(item.title.as_deref(), &item.preview_text);
        let hash = embed_text_hash(&embed_input);
        let (scale, bytes) = quantise_int8(vec, vec.len()).unwrap();
        assert!(
            store
                .set_item_vector(
                    item_id,
                    &hash,
                    model,
                    version,
                    vec.len() as u16,
                    scale,
                    &bytes,
                    ts,
                )
                .unwrap()
        );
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

        let mut policy = admin_store.load_agent_policy().unwrap();
        policy.blocked_bundles.insert("com.secret.vault".to_owned());
        admin_store.save_agent_policy(&policy).unwrap();

        let local_secret = "local-only-secret-do-not-expose";
        let local_id = store_text(
            &mut admin_store,
            clock.as_ref(),
            local_secret,
            false,
            true,
            None,
        );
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

        // 1. Public shell + CSP (with worker-src 'self') + /sw.js + /health.
        let (st, hdrs, html) = http_call(addr, "GET", "/", None, None, &[], b"").await;
        assert_eq!(st, 200);
        assert!(hdrs["content-security-policy"].contains("script-src 'self'"));
        assert!(hdrs["content-security-policy"].contains("worker-src 'self'"));
        assert!(!hdrs["content-security-policy"].contains("unsafe-inline"));
        assert!(!String::from_utf8_lossy(&html).contains(local_secret));

        let (st, hdrs, sw_body) = http_call(addr, "GET", "/sw.js", None, None, &[], b"").await;
        assert_eq!(st, 200);
        assert!(hdrs["content-type"].starts_with("application/javascript"));
        assert_eq!(hdrs["service-worker-allowed"], "/");
        assert!(String::from_utf8_lossy(&sw_body).contains("/share"));

        let (st, _, _) = http_call(addr, "GET", "/health", None, None, &[], b"").await;
        assert_eq!(st, 200);

        // 2. Unauthenticated & wrong-token requests get 401.
        let (st, hdrs, _) = http_call(addr, "GET", "/now", None, None, &[], b"").await;
        assert_eq!(st, 401);
        assert!(hdrs.contains_key("www-authenticate"));
        let (st, _, _) = http_call(addr, "GET", "/now", Some("shf_invalid"), None, &[], b"").await;
        assert_eq!(st, 401);

        // 3. Local-only & blocked-bundle clips are invisible.
        let (st, _, body) = http_call(addr, "GET", "/now", Some(&rw.token), None, &[], b"").await;
        assert_eq!(st, 200);
        let now_json: Value = serde_json::from_slice(&body).unwrap();
        assert!(now_json["item"].is_null());

        let (st, _, _) = http_call(
            addr,
            "GET",
            &format!("/item/{local_id}"),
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
            &format!("/item/{local_id}"),
            Some(&rw.token),
            None,
            &[],
            b"",
        )
        .await;
        assert_eq!(st, 405);

        // 6. Scope/capability enforcement.
        for (method, path) in [
            ("POST", "/clip"),
            ("POST", "/trigger"),
            ("POST", "/handoff"),
            ("GET", "/handoff"),
        ] {
            let (st, _, _) = http_call(addr, method, path, Some(&ro.token), None, &[], b"").await;
            assert_eq!(st, 403, "expected 403 for read-only {method} {path}");
        }
        for (method, path) in [
            ("GET", "/now"),
            ("GET", "/search?q=test"),
            ("GET", "/events"),
            ("POST", "/trigger"),
            ("POST", "/handoff"),
        ] {
            let (st, _, _) = http_call(addr, method, path, Some(&wo.token), None, &[], b"").await;
            assert_eq!(st, 403, "expected 403 for write-only {method} {path}");
        }

        // 7. POST /clip + SQLite idempotency + conflict (409) + GET /now (JSON & plain text).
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
        assert_eq!(posted["item"]["actor"]["kind"], "human");
        assert_eq!(posted["item"]["actor"]["name"], "Motorola Edge");
        assert_eq!(posted["item"]["text"], "hello from motorola edge");
        assert_eq!(posted["deduplicated"], false);

        // Retry with same idempotency key returns 200 and same item ID.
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

        // Different payload under same key returns 409 Conflict.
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

        // Write-only token duplicate post returns minimal receipt.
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

        // Search returns exact hit + audit log uses route template without query text.
        let (st, _, search_body) = http_call(
            addr,
            "GET",
            "/search?q=motorola-secret-needle&limit=10",
            Some(&ro.token),
            None,
            &[],
            b"",
        )
        .await;
        assert_eq!(st, 200);
        let search_json: Value = serde_json::from_slice(&search_body).unwrap();
        assert_eq!(search_json["count"], 0);

        let audit = run_inbox_command(
            &mut admin_store,
            &[
                "audit".to_owned(),
                "--token".to_owned(),
                ro.record.id.clone(),
                "--limit".to_owned(),
                "10".to_owned(),
            ],
        )
        .unwrap();
        let audit_str = audit.to_string();
        assert!(audit_str.contains("/search"));
        assert!(!audit_str.contains("motorola-secret-needle"));

        // Revocation takes effect immediately.
        let revoked = admin_store
            .revoke_inbox_token(&rw.record.id, clock.as_ref())
            .unwrap();
        assert!(matches!(revoked, RevokeInboxOutcome::Revoked(_)));
        let (st, _, _) = http_call(addr, "GET", "/now", Some(&rw.token), None, &[], b"").await;
        assert_eq!(st, 401);

        // CLI token create supports --caps / --archive / --max-age-secs and exposes them.
        let created = run_inbox_command(
            &mut admin_store,
            &[
                "token".to_owned(),
                "create".to_owned(),
                "--name".to_owned(),
                "Archive Phone".to_owned(),
                "--archive".to_owned(),
                "--caps".to_owned(),
                "now:read,search:read".to_owned(),
            ],
        )
        .unwrap();
        let caps = created["capabilities"].as_array().unwrap();
        assert!(caps.iter().any(|v| v == "archive:read"));
        assert!(created["max_age_secs"].is_null());

        let list_out = run_inbox_command(
            &mut admin_store,
            &["token".to_owned(), "list".to_owned(), "--json".to_owned()],
        )
        .unwrap();
        assert_eq!(list_out["count"], 3);

        shutdown_tx.send_replace(true);
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn privacy_window_24h_and_archive_read_and_idempotency_restart() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(FakeClock::new(1_766_700_000_000));
        let mut store = ShelfStore::open(
            &StoreConfig::new(dir.path().to_path_buf()),
            DeviceId::new("box"),
        )
        .unwrap();

        let default_tok = store
            .create_inbox_token("Phone 24h", InboxTokenScope::ReadWrite, clock.as_ref())
            .unwrap();
        let archive_tok = store
            .create_inbox_token_with_options(
                "Archive Phone",
                InboxTokenScope::ReadWrite,
                Some(vec![
                    InboxCapability::NowRead,
                    InboxCapability::SearchRead,
                    InboxCapability::ArchiveRead,
                    InboxCapability::ClipWrite,
                ]),
                None,
                clock.as_ref(),
            )
            .unwrap();

        let old_unsaved = store_text(
            &mut store,
            clock.as_ref(),
            "old-unsaved-secret",
            false,
            false,
            None,
        );
        clock.advance(1_000);
        let old_saved = store_text(
            &mut store,
            clock.as_ref(),
            "old-saved-bookmark",
            true,
            false,
            None,
        );
        // Advance 25 hours so both clips predate the default 24h window.
        clock.advance(25 * 3_600 * 1_000);

        let (addr, tx1, h1) = spawn_test_server(dir.path(), Arc::clone(&clock)).await;

        // Default token sees saved clip on /now and /search, NOT old unsaved clip.
        let (st, _, body) = http_call(
            addr,
            "GET",
            "/now",
            Some(&default_tok.token),
            None,
            &[],
            b"",
        )
        .await;
        assert_eq!(st, 200);
        let now_json: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(now_json["item"]["id"], old_saved.to_string());

        let (st, _, _) = http_call(
            addr,
            "GET",
            &format!("/item/{old_unsaved}"),
            Some(&default_tok.token),
            None,
            &[],
            b"",
        )
        .await;
        assert_eq!(st, 404);

        let (st, _, search_body) = http_call(
            addr,
            "GET",
            "/search?q=old-unsaved",
            Some(&default_tok.token),
            None,
            &[],
            b"",
        )
        .await;
        assert_eq!(st, 200);
        let sj: Value = serde_json::from_slice(&search_body).unwrap();
        assert_eq!(sj["count"], 0);

        // archive:read token CAN fetch old unsaved clip directly and via /search.
        let (st, _, _) = http_call(
            addr,
            "GET",
            &format!("/item/{old_unsaved}"),
            Some(&archive_tok.token),
            None,
            &[],
            b"",
        )
        .await;
        assert_eq!(st, 200);

        let (st, _, search_body) = http_call(
            addr,
            "GET",
            "/search?q=old-unsaved",
            Some(&archive_tok.token),
            None,
            &[],
            b"",
        )
        .await;
        assert_eq!(st, 200);
        let sj: Value = serde_json::from_slice(&search_body).unwrap();
        assert_eq!(sj["count"], 1);

        // Idempotency key survives full InboxState rebuild/restart via SQLite.
        let (st, _, first) = http_call(
            addr,
            "POST",
            "/clip",
            Some(&default_tok.token),
            Some("text/plain"),
            &[("X-Shelf-Idempotency-Key", "survive-restart-1")],
            b"persisted-idempotent-clip",
        )
        .await;
        assert_eq!(st, 201);
        let first_id = serde_json::from_slice::<Value>(&first).unwrap()["item"]["id"]
            .as_str()
            .unwrap()
            .to_owned();

        tx1.send_replace(true);
        h1.await.unwrap();

        let (addr2, tx2, h2) = spawn_test_server(dir.path(), Arc::clone(&clock)).await;
        let (st, _, replay) = http_call(
            addr2,
            "POST",
            "/clip",
            Some(&default_tok.token),
            Some("text/plain"),
            &[("X-Shelf-Idempotency-Key", "survive-restart-1")],
            b"persisted-idempotent-clip",
        )
        .await;
        assert_eq!(st, 200);
        let replay_json: Value = serde_json::from_slice(&replay).unwrap();
        assert_eq!(replay_json["item"]["id"], first_id);
        assert_eq!(replay_json["deduplicated"], true);

        tx2.send_replace(true);
        h2.await.unwrap();
    }

    #[tokio::test]
    async fn rate_limiting_burst_and_stricter_trigger_limit() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(FakeClock::new(1_766_700_000_000));
        let mut store = ShelfStore::open(
            &StoreConfig::new(dir.path().to_path_buf()),
            DeviceId::new("box"),
        )
        .unwrap();
        let tok = store
            .create_inbox_token("Burst Phone", InboxTokenScope::ReadWrite, clock.as_ref())
            .unwrap();

        let (addr, tx, handle) = spawn_test_server(dir.path(), Arc::clone(&clock)).await;

        // Trigger bucket has burst 5; 6th request gets 429 + Retry-After.
        let payload = json!({ "action": "ask_agent" }).to_string();
        for i in 0..5 {
            let (st, _, _) = http_call(
                addr,
                "POST",
                "/trigger",
                Some(&tok.token),
                Some("application/json"),
                &[],
                payload.as_bytes(),
            )
            .await;
            assert_eq!(st, 201, "trigger {i} should succeed");
        }
        let (st, hdrs, body) = http_call(
            addr,
            "POST",
            "/trigger",
            Some(&tok.token),
            Some("application/json"),
            &[],
            payload.as_bytes(),
        )
        .await;
        assert_eq!(st, 429);
        assert!(hdrs.contains_key("retry-after"));
        let err: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(err["error"], "rate_limited");

        // General bucket has burst 40; note 6 /trigger calls didn't consume general bucket?
        // Actually /trigger checks trigger bucket directly; general bucket allows 40.
        for _ in 0..40 {
            let (st, _, _) = http_call(addr, "GET", "/now", Some(&tok.token), None, &[], b"").await;
            assert_eq!(st, 200);
        }
        let (st, hdrs, _) = http_call(addr, "GET", "/now", Some(&tok.token), None, &[], b"").await;
        assert_eq!(st, 429);
        assert!(hdrs.contains_key("retry-after"));

        // Advancing clock refills tokens.
        clock.advance(10_000);
        let (st, _, _) = http_call(addr, "GET", "/now", Some(&tok.token), None, &[], b"").await;
        assert_eq!(st, 200);

        tx.send_replace(true);
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn hybrid_and_meaning_search_enforces_policy_window_and_degrades_gracefully() {
        let dir = tempfile::tempdir().unwrap();
        let sock_dir = tempfile::tempdir().unwrap();
        let sock_path = sock_dir.path().join("sense.sock");
        let clock = Arc::new(FakeClock::new(1_766_700_000_000));
        let mut store = ShelfStore::open(
            &StoreConfig::new(dir.path().to_path_buf()),
            DeviceId::new("box"),
        )
        .unwrap();
        let mut policy = store.load_agent_policy().unwrap();
        policy.blocked_bundles.insert("com.secret.vault".to_owned());
        store.save_agent_policy(&policy).unwrap();

        let tok = store
            .create_inbox_token("Search Phone", InboxTokenScope::ReadWrite, clock.as_ref())
            .unwrap();
        let archive_tok = store
            .create_inbox_token_with_options(
                "Archive Search",
                InboxTokenScope::ReadWrite,
                Some(vec![
                    InboxCapability::SearchRead,
                    InboxCapability::ArchiveRead,
                ]),
                None,
                clock.as_ref(),
            )
            .unwrap();

        let dim = 64;
        // Old unsaved clip matches vector axis 0 strongly but should be hidden for default 24h token.
        let old_id = store_text(
            &mut store,
            clock.as_ref(),
            "ancient billing memo",
            false,
            false,
            None,
        );
        index_item(
            &mut store,
            old_id,
            "embeddinggemma-2-q4",
            "v1",
            &blend_vec(dim, 0, 0.9, 3, 0.435),
            clock.now_unix_ms(),
        );
        clock.advance(25 * 3_600 * 1_000);

        let exact_id = store_text(
            &mut store,
            clock.as_ref(),
            "quarterly invoice receipt",
            false,
            false,
            None,
        );
        let meaning_id = store_text(
            &mut store,
            clock.as_ref(),
            "monthly billing statement",
            false,
            false,
            None,
        );
        let blocked_id = store_text(
            &mut store,
            clock.as_ref(),
            "vault financial report",
            false,
            false,
            Some("com.secret.vault"),
        );

        let now = clock.now_unix_ms();
        index_item(
            &mut store,
            exact_id,
            "embeddinggemma-2-q4",
            "v1",
            &unit_vec(dim, 0),
            now,
        );
        index_item(
            &mut store,
            meaning_id,
            "embeddinggemma-2-q4",
            "v1",
            &blend_vec(dim, 0, 0.8, 1, 0.6),
            now,
        );
        index_item(
            &mut store,
            blocked_id,
            "embeddinggemma-2-q4",
            "v1",
            &blend_vec(dim, 0, 0.95, 2, 0.312),
            now,
        );

        // 1. Degrades gracefully when sense.sock is absent: exact hit still returns 200.
        let (addr_no_sense, tx0, h0) =
            spawn_test_server_with_sense(dir.path(), Arc::clone(&clock), Some(sock_path.clone()))
                .await;
        let (st, _, body) = http_call(
            addr_no_sense,
            "GET",
            "/search?q=invoice&mode=hybrid",
            Some(&tok.token),
            None,
            &[],
            b"",
        )
        .await;
        assert_eq!(st, 200);
        let j: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(j["items"].as_array().unwrap().len(), 1);
        assert_eq!(j["items"][0]["id"], exact_id.to_string());
        assert_eq!(j["meaning_status"], "sense_unavailable");
        tx0.send_replace(true);
        h0.await.unwrap();

        // 2. With mock sense.sock: hybrid returns exact + meaning, hides blocked + >24h unsaved.
        let mock = spawn_mock_sense(&sock_path, "embeddinggemma-2-q4", "v1", unit_vec(dim, 0), 3);
        let (addr, tx, h) =
            spawn_test_server_with_sense(dir.path(), Arc::clone(&clock), Some(sock_path)).await;

        let (st, _, body) = http_call(
            addr,
            "GET",
            "/search?q=invoice&mode=hybrid",
            Some(&tok.token),
            None,
            &[],
            b"",
        )
        .await;
        assert_eq!(st, 200);
        let j: Value = serde_json::from_slice(&body).unwrap();
        let ids: Vec<&str> = j["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["id"].as_str().unwrap())
            .collect();
        assert_eq!(j["meaning_status"], "ok");
        assert!(ids.contains(&exact_id.to_string().as_str()));
        assert!(ids.contains(&meaning_id.to_string().as_str()));
        assert!(!ids.contains(&blocked_id.to_string().as_str()));
        assert!(!ids.contains(&old_id.to_string().as_str()));
        assert_eq!(j["items"][0]["match_source"], "exact");
        assert_eq!(j["items"][1]["match_source"], "meaning");

        // mode=meaning returns only meaning hits (including old_id when archive:read is granted).
        let (st, _, body) = http_call(
            addr,
            "GET",
            "/search?q=invoice&mode=meaning",
            Some(&archive_tok.token),
            None,
            &[],
            b"",
        )
        .await;
        assert_eq!(st, 200);
        let j: Value = serde_json::from_slice(&body).unwrap();
        let ids: Vec<&str> = j["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["id"].as_str().unwrap())
            .collect();
        assert!(ids.contains(&old_id.to_string().as_str()));
        assert!(!ids.contains(&blocked_id.to_string().as_str()));

        // Third request hits warm VectorIndex cache cleanly.
        let (st, _, _) = http_call(
            addr,
            "GET",
            "/search?q=invoice&mode=meaning",
            Some(&tok.token),
            None,
            &[],
            b"",
        )
        .await;
        assert_eq!(st, 200);

        tx.send_replace(true);
        h.await.unwrap();
        mock.join().unwrap();
    }

    #[tokio::test]
    async fn sse_events_live_replay_policy_cap_and_revocation() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(FakeClock::new(1_766_700_000_000));
        let mut store = ShelfStore::open(
            &StoreConfig::new(dir.path().to_path_buf()),
            DeviceId::new("box"),
        )
        .unwrap();
        let tok = store
            .create_inbox_token("SSE Phone", InboxTokenScope::ReadWrite, clock.as_ref())
            .unwrap();
        let (addr, tx, handle) = spawn_test_server(dir.path(), Arc::clone(&clock)).await;

        let (st, hdrs, mut s1, mut buf1) = open_sse(addr, "/events", &tok.token, None).await;
        assert_eq!(st, 200);
        assert!(hdrs["content-type"].starts_with("text/event-stream"));
        assert_eq!(hdrs["x-accel-buffering"], "no");

        // Local-only clip must NEVER emit an SSE frame.
        let secret_body = "super-secret-local-only-sse-body";
        store_text(&mut store, clock.as_ref(), secret_body, false, true, None);

        // Public POST /clip wakes SSE immediately with metadata-only frame (never body text).
        let public_body = "hello-sse-never-in-frame";
        let (st, _, posted) = http_call(
            addr,
            "POST",
            "/clip",
            Some(&tok.token),
            Some("text/plain"),
            &[],
            public_body.as_bytes(),
        )
        .await;
        assert_eq!(st, 201);
        let posted_id = serde_json::from_slice::<Value>(&posted).unwrap()["item"]["id"]
            .as_str()
            .unwrap()
            .to_owned();

        let text =
            read_sse_until(&mut s1, &mut buf1, "event: stored", Duration::from_secs(3)).await;
        assert!(text.contains(&posted_id));
        assert!(!text.contains(public_body));
        assert!(!text.contains(secret_body));

        // Handoff offer emits `handoff_offered` metadata frame without touching host clipboard.
        let (st, _, handoff_resp) = http_call(
            addr,
            "POST",
            "/handoff",
            Some(&tok.token),
            Some("application/json"),
            &[],
            json!({ "item_id": posted_id, "to_device": "MacBook", "ttl_secs": 120 })
                .to_string()
                .as_bytes(),
        )
        .await;
        assert_eq!(st, 201);
        let hj: Value = serde_json::from_slice(&handoff_resp).unwrap();
        assert_eq!(hj["status"], "offered");
        assert_eq!(hj["to_device"], "MacBook");

        let text2 = read_sse_until(
            &mut s1,
            &mut buf1,
            "event: handoff_offered",
            Duration::from_secs(3),
        )
        .await;
        assert!(text2.contains("handoff_offered"));

        // GET /handoff lists active offer.
        let (st, _, list_body) = http_call(
            addr,
            "GET",
            "/handoff?to_device=MacBook",
            Some(&tok.token),
            None,
            &[],
            b"",
        )
        .await;
        assert_eq!(st, 200);
        let lj: Value = serde_json::from_slice(&list_body).unwrap();
        assert_eq!(lj["count"], 1);

        // Last-Event-ID replay delivers missed events strictly after seq 0.
        let (st, _, mut sr, mut bufr) = open_sse(addr, "/events", &tok.token, Some("0")).await;
        assert_eq!(st, 200);
        let replay =
            read_sse_until(&mut sr, &mut bufr, "event: stored", Duration::from_secs(3)).await;
        assert!(replay.contains(&posted_id));

        // Dedicated MAX_SSE_CONNS (8) cap: open 6 more streams (total 8), 9th gets 503.
        let mut extras = Vec::new();
        for _ in 0..6 {
            let (st, _, s, _) = open_sse(addr, "/events", &tok.token, None).await;
            assert_eq!(st, 200);
            extras.push(s);
        }
        let (st, _, _) = http_call(addr, "GET", "/events", Some(&tok.token), None, &[], b"").await;
        assert_eq!(st, 503);

        // Regular /now still succeeds while all 8 SSE slots are occupied!
        let (st, _, _) = http_call(addr, "GET", "/now", Some(&tok.token), None, &[], b"").await;
        assert_eq!(st, 200);

        // Revoking token terminates live SSE stream on next poll cycle (< 1 s).
        store
            .revoke_inbox_token(&tok.record.id, clock.as_ref())
            .unwrap();
        let mut sink = [0u8; 256];
        let eof = timeout(Duration::from_secs(3), async {
            loop {
                let n = s1.read(&mut sink).await.unwrap();
                if n == 0 {
                    break true;
                }
            }
        })
        .await
        .expect("SSE stream did not terminate after token revocation");
        assert!(eof);

        drop(extras);
        drop(sr);
        drop(s1);
        tx.send_replace(true);
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn multipart_upload_json_batch_and_trigger_allowlist() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(FakeClock::new(1_766_700_000_000));
        let mut store = ShelfStore::open(
            &StoreConfig::new(dir.path().to_path_buf()),
            DeviceId::new("box"),
        )
        .unwrap();
        let tok = store
            .create_inbox_token("Share Phone", InboxTokenScope::ReadWrite, clock.as_ref())
            .unwrap();
        let (addr, tx, handle) = spawn_test_server(dir.path(), Arc::clone(&clock)).await;

        // 1. Multipart PNG image + title + url.
        let boundary = "----ShelfTestBoundary7MA4YWxkTrZu0gW";
        let png = tiny_png();
        let mut mp = Vec::new();
        mp.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"title\"\r\n\r\nWhiteboard\r\n\
                 --{boundary}\r\nContent-Disposition: form-data; name=\"url\"\r\n\r\nhttps://example.com/board\r\n\
                 --{boundary}\r\nContent-Disposition: form-data; name=\"media\"; filename=\"shot.png\"\r\nContent-Type: image/png\r\n\r\n"
            )
            .as_bytes(),
        );
        mp.extend_from_slice(&png);
        mp.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        let (st, _, body) = http_call(
            addr,
            "POST",
            "/clip",
            Some(&tok.token),
            Some(&format!("multipart/form-data; boundary={boundary}")),
            &[],
            &mp,
        )
        .await;
        assert_eq!(st, 201);
        let j: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(j["item"]["kind"], "image");
        assert_eq!(j["item"]["title"], "Whiteboard");
        assert_eq!(j["item"]["source_url"], "https://example.com/board");

        // 2. JSON batch upload (Handful / multi-item share).
        let batch_body = json!({
            "items": [
                { "text": "first handful item" },
                { "text": "second handful item", "title": "Note 2" }
            ]
        })
        .to_string();
        let (st, _, body) = http_call(
            addr,
            "POST",
            "/clip",
            Some(&tok.token),
            Some("application/json"),
            &[],
            batch_body.as_bytes(),
        )
        .await;
        assert_eq!(st, 201);
        let bj: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(bj["count"], 2);

        // 3. Trigger allowlist rejects unknown actions and accepts valid neutral actions.
        let (st, _, _) = http_call(
            addr,
            "POST",
            "/trigger",
            Some(&tok.token),
            Some("application/json"),
            &[],
            json!({ "action": "rm_rf_everything" })
                .to_string()
                .as_bytes(),
        )
        .await;
        assert_eq!(st, 400);

        let (st, _, trig_body) = http_call(
            addr,
            "POST",
            "/trigger",
            Some(&tok.token),
            Some("application/json"),
            &[],
            json!({ "action": "summarise", "detail": "quick check" })
                .to_string()
                .as_bytes(),
        )
        .await;
        assert_eq!(st, 201);
        let tj: Value = serde_json::from_slice(&trig_body).unwrap();
        assert_eq!(tj["action"], "summarise");
        assert!(tj["event_id"].as_str().unwrap().starts_with("ev-"));

        tx.send_replace(true);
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

    #[test]
    fn multipart_parser_handles_rfc2046_edge_cases() {
        // 1. Quoted boundary containing a space.
        let boundary =
            extract_multipart_boundary("multipart/form-data; boundary=\"Shelf Test Boundary\"")
                .unwrap();
        assert_eq!(boundary, "Shelf Test Boundary");

        // Unbalanced quotes and unquoted spaces are rejected.
        assert!(
            extract_multipart_boundary("multipart/form-data; boundary=\"unclosed").is_err(),
            "unbalanced boundary quote must fail"
        );
        assert!(
            extract_multipart_boundary("multipart/form-data; boundary=has space").is_err(),
            "unquoted space in boundary must fail"
        );
        assert!(
            extract_multipart_boundary("multipart/form-data; boundary=\"trailing \"").is_err(),
            "trailing space in boundary must fail"
        );

        // 2. Quoted filename containing `;name=text.png` still extracts `media`.
        let hdr = "Content-Disposition: form-data; filename=\"a;name=text.png\"; name=\"media\"";
        assert_eq!(parse_disposition_name(hdr).as_deref(), Some("media"));

        // 3. Embedded `--boundary` mid-line in text part and LF-only headers with `\r\n\r\n` body.
        let mut lf_body = Vec::new();
        lf_body.extend_from_slice(
            format!(
                "--{boundary}\nContent-Disposition: form-data; name=\"text\"\n\nhello --{boundary} world\r\n\r\nafter-crlfcrlf\n--{boundary}--\n"
            )
            .as_bytes(),
        );
        let parsed = parse_multipart_clip(&boundary, &lf_body, None, None, false, None).unwrap();
        let text = String::from_utf8(parsed.representations[0].bytes.clone()).unwrap();
        assert!(text.contains(&format!("hello --{boundary} world")));
        assert!(text.contains("after-crlfcrlf"));

        // 4. Embedded `--boundary` mid-line inside PNG bytes does not truncate the image.
        let mut png = tiny_png();
        png.extend_from_slice(format!("--{boundary}junk").as_bytes());
        let mut mp_png = Vec::new();
        mp_png.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; filename=\"a;name=text.png\"; name=\"media\"\r\nContent-Type: image/png\r\n\r\n"
            )
            .as_bytes(),
        );
        mp_png.extend_from_slice(&png);
        mp_png.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let parsed_png = parse_multipart_clip(&boundary, &mp_png, None, None, false, None).unwrap();
        assert_eq!(parsed_png.representations[0].bytes, png);

        // 5. Preamble before offset-0 boundary is rejected.
        let mut preamble = b"junk\r\n".to_vec();
        preamble.extend_from_slice(&lf_body);
        assert!(parse_multipart_clip(&boundary, &preamble, None, None, false, None).is_err());

        // 6. Header separator beyond 8 KiB is rejected.
        let mut huge_hdr =
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"text\"\r\nX-Pad: ")
                .into_bytes();
        huge_hdr.resize(huge_hdr.len() + MAX_MULTIPART_HEADER_BYTES + 128, b'a');
        huge_hdr.extend_from_slice(format!("\r\n\r\nbody\r\n--{boundary}--\r\n").as_bytes());
        assert!(parse_multipart_clip(&boundary, &huge_hdr, None, None, false, None).is_err());
    }

    #[tokio::test]
    async fn me_handoff_scoping_events_privacy_and_purge_reset() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(FakeClock::new(1_766_700_000_000));
        let mut store = ShelfStore::open(
            &StoreConfig::new(dir.path().to_path_buf()),
            DeviceId::new("box"),
        )
        .unwrap();

        let dev_a = store
            .create_inbox_token("Phone A", InboxTokenScope::ReadWrite, clock.as_ref())
            .unwrap();
        let dev_b = store
            .create_inbox_token("Phone B", InboxTokenScope::ReadWrite, clock.as_ref())
            .unwrap();
        let dev_c = store
            .create_inbox_token("Phone C", InboxTokenScope::ReadWrite, clock.as_ref())
            .unwrap();
        let custom = store
            .create_inbox_token_with_options(
                "Trigger Only",
                InboxTokenScope::WriteOnly,
                Some(vec![InboxCapability::Trigger]),
                Some(3600),
                clock.as_ref(),
            )
            .unwrap();

        // Record an old item-less trigger and an old erased event (> 24h ago).
        let old_trigger_seq = store
            .record_trigger_event_with_detail(
                "summarise",
                None,
                Some("Phone A"),
                None,
                clock.as_ref(),
            )
            .unwrap()
            .seq;
        let gone_id = ItemId::from_unix_ms(clock.now_unix_ms(), [0xAB; 10]);
        store
            .record_kind_event(
                clock.now_unix_ms(),
                Some(gone_id),
                EVENT_KIND_ERASED,
                Some("box"),
                None,
            )
            .unwrap();

        clock.advance(25 * 3_600 * 1_000);

        let item_id = store_text(
            &mut store,
            clock.as_ref(),
            "handoff payload",
            false,
            false,
            None,
        );
        // Recent pasted event must NEVER be emitted to phones.
        store
            .record_kind_event(
                clock.now_unix_ms(),
                Some(item_id),
                EVENT_KIND_PASTED,
                Some("com.apple.Terminal"),
                None,
            )
            .unwrap();
        // Handoff offer from Phone A -> Phone B (Phone C must NOT see it).
        store
            .create_handoff_offer(item_id, "Phone A", "Phone B", 120, clock.as_ref())
            .unwrap();

        let (addr, tx, handle) = spawn_test_server(dir.path(), Arc::clone(&clock)).await;

        // 1. GET /me works for custom token lacking now:read / search:read.
        let (st, _, body) =
            http_call(addr, "GET", "/me", Some(&custom.token), None, &[], b"").await;
        assert_eq!(st, 200);
        let me: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(me["device"], "Trigger Only");
        assert_eq!(me["capabilities"], json!(["trigger"]));
        assert_eq!(me["max_age_secs"], 3600);

        // 403 and /now both expose capabilities.
        let (st, _, body) =
            http_call(addr, "GET", "/now", Some(&custom.token), None, &[], b"").await;
        assert_eq!(st, 403);
        let err403: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(err403["capabilities"], json!(["trigger"]));

        let (st, _, body) =
            http_call(addr, "GET", "/now", Some(&dev_a.token), None, &[], b"").await;
        assert_eq!(st, 200);
        let now_j: Value = serde_json::from_slice(&body).unwrap();
        assert!(now_j["capabilities"].is_array());

        // 2. GET /handoff scopes strictly to sender or recipient.
        for (tok, expected) in [(&dev_a.token, 1), (&dev_b.token, 1), (&dev_c.token, 0)] {
            let (st, _, body) = http_call(addr, "GET", "/handoff", Some(tok), None, &[], b"").await;
            assert_eq!(st, 200);
            let hj: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(hj["count"], expected);
        }

        // 3. /events for Phone C hides Phone A->B handoff, excludes `pasted`, and hides >24h
        //    item-less triggers and erased IDs.
        let replay_cursor = (old_trigger_seq - 1).to_string();
        let (st, _, mut sc, mut bufc) =
            open_sse(addr, "/events", &dev_c.token, Some(&replay_cursor)).await;
        assert_eq!(st, 200);
        // Post a fresh visible clip as a sentinel so we know replay has caught up.
        let (st, _, posted) = http_call(
            addr,
            "POST",
            "/clip",
            Some(&dev_c.token),
            Some("text/plain"),
            &[],
            b"sentinel clip",
        )
        .await;
        assert_eq!(st, 201);
        let sentinel_id = serde_json::from_slice::<Value>(&posted).unwrap()["item"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let replay_c =
            read_sse_until(&mut sc, &mut bufc, &sentinel_id, Duration::from_secs(3)).await;
        assert!(!replay_c.contains("event: handoff_offered"));
        assert!(!replay_c.contains("event: pasted"));
        assert!(!replay_c.contains("event: trigger"));
        assert!(!replay_c.contains(&gone_id.to_string()));
        drop(sc);

        // Phone B (recipient) DOES see the handoff_offered event.
        let (st, _, mut sb, mut bufb) = open_sse(addr, "/events", &dev_b.token, Some("0")).await;
        assert_eq!(st, 200);
        let replay_b = read_sse_until(
            &mut sb,
            &mut bufb,
            "event: handoff_offered",
            Duration::from_secs(3),
        )
        .await;
        assert!(replay_b.contains("handoff_offered"));
        assert!(!replay_b.contains("event: pasted"));
        drop(sb);

        // 4. Purging events causes `event: reset` when Last-Event-ID predates purge.
        store.clear_events().unwrap();
        let (st, _, mut sr, mut bufr) = open_sse(addr, "/events", &dev_a.token, Some("1")).await;
        assert_eq!(st, 200);
        let reset_text =
            read_sse_until(&mut sr, &mut bufr, "event: reset", Duration::from_secs(3)).await;
        assert!(reset_text.contains("\"reason\":\"lagged\""));
        drop(sr);

        tx.send_replace(true);
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn sse_slow_consumer_send_times_out() {
        let (tx, _rx) = mpsc::channel::<Bytes>(1);
        // Fill the channel and never drain it.
        tx.send(Bytes::from_static(b"fill")).await.unwrap();
        let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let start = tokio::time::Instant::now();
        let sent =
            sse_send_bounded(&tx, &mut shutdown_rx, Bytes::from_static(b"data: slow\n\n")).await;
        assert!(!sent, "full slow SSE channel must time out");
        assert!(start.elapsed() >= SSE_SEND_TIMEOUT - Duration::from_millis(200));
    }

    #[tokio::test]
    async fn batch_clip_idempotency_dedup_and_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(FakeClock::new(1_766_700_000_000));
        let mut store = ShelfStore::open(
            &StoreConfig::new(dir.path().to_path_buf()),
            DeviceId::new("box"),
        )
        .unwrap();
        let tok = store
            .create_inbox_token("Batch Phone", InboxTokenScope::ReadWrite, clock.as_ref())
            .unwrap();
        let (addr, tx, handle) = spawn_test_server(dir.path(), Arc::clone(&clock)).await;

        let batch = json!({
            "items": [
                { "text": "batch one" },
                { "text": "batch two" }
            ]
        })
        .to_string();

        let (st, _, b1) = http_call(
            addr,
            "POST",
            "/clip",
            Some(&tok.token),
            Some("application/json"),
            &[("X-Shelf-Idempotency-Key", "batch-key-1")],
            batch.as_bytes(),
        )
        .await;
        assert_eq!(st, 201);
        let j1: Value = serde_json::from_slice(&b1).unwrap();
        assert_eq!(j1["count"], 2);
        assert_eq!(j1["deduplicated"], false);

        // Retry with same batch key deduplicates cleanly with 200 and identical IDs.
        let (st, _, b2) = http_call(
            addr,
            "POST",
            "/clip",
            Some(&tok.token),
            Some("application/json"),
            &[("X-Shelf-Idempotency-Key", "batch-key-1")],
            batch.as_bytes(),
        )
        .await;
        assert_eq!(st, 200);
        let j2: Value = serde_json::from_slice(&b2).unwrap();
        assert_eq!(j2["deduplicated"], true);
        assert_eq!(j2["items"][0]["item"]["id"], j1["items"][0]["item"]["id"]);
        assert_eq!(j2["items"][1]["item"]["id"], j1["items"][1]["item"]["id"]);

        // Conflicting second item under same batch key returns 409 without storing first item.
        let conflict_batch = json!({
            "items": [
                { "text": "brand new first item" },
                { "text": "conflicting second item" }
            ]
        })
        .to_string();
        let (st, _, _) = http_call(
            addr,
            "POST",
            "/clip",
            Some(&tok.token),
            Some("application/json"),
            &[("X-Shelf-Idempotency-Key", "batch-key-1")],
            conflict_batch.as_bytes(),
        )
        .await;
        assert_eq!(st, 409);

        let (st, _, sb) = http_call(
            addr,
            "GET",
            "/search?q=brand+new+first",
            Some(&tok.token),
            None,
            &[],
            b"",
        )
        .await;
        assert_eq!(st, 200);
        let sj: Value = serde_json::from_slice(&sb).unwrap();
        assert_eq!(sj["count"], 0);

        tx.send_replace(true);
        handle.await.unwrap();
    }

    #[tokio::test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test owns and joins the blocking mock sense.sock listener thread"
    )]
    async fn hybrid_search_caps_limit_and_releases_store_lock_during_sense_ipc() {
        let dir = tempfile::tempdir().unwrap();
        let sock_dir = tempfile::tempdir().unwrap();
        let sock_path = sock_dir.path().join("sense-slow.sock");
        let clock = Arc::new(FakeClock::new(1_766_700_000_000));
        let mut store = ShelfStore::open(
            &StoreConfig::new(dir.path().to_path_buf()),
            DeviceId::new("box"),
        )
        .unwrap();
        let tok = store
            .create_inbox_token("Lock Phone", InboxTokenScope::ReadWrite, clock.as_ref())
            .unwrap();

        let dim = 64;
        let exact_id = store_text(
            &mut store,
            clock.as_ref(),
            "invoice alpha",
            false,
            false,
            None,
        );
        let meaning_id = store_text(
            &mut store,
            clock.as_ref(),
            "billing statement",
            false,
            false,
            None,
        );
        let now = clock.now_unix_ms();
        index_item(
            &mut store,
            exact_id,
            "embeddinggemma-2-q4",
            "v1",
            &unit_vec(dim, 0),
            now,
        );
        index_item(
            &mut store,
            meaning_id,
            "embeddinggemma-2-q4",
            "v1",
            &blend_vec(dim, 0, 0.85, 1, 0.52),
            now,
        );

        // Mock sense.sock blocks until a channel releases it, proving GET /now succeeds while
        // mode=meaning IPC is still in flight.
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let listener = UnixListener::bind(&sock_path).unwrap();
        let sense_thread = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            reader.read_line(&mut line).unwrap();
            started_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            let resp = json!({
                "ok": true,
                "model_name": "embeddinggemma-2-q4",
                "model_version": "v1",
                "dim": dim,
                "vec": unit_vec(dim, 0),
            });
            let mut out = serde_json::to_vec(&resp).unwrap();
            out.push(b'\n');
            stream.write_all(&out).unwrap();
            stream.flush().unwrap();
        });

        let (addr, tx, handle) =
            spawn_test_server_with_sense(dir.path(), Arc::clone(&clock), Some(sock_path)).await;

        let tok_search = tok.token.clone();
        let search_task = tokio::spawn(async move {
            http_call(
                addr,
                "GET",
                "/search?q=invoice&mode=meaning&limit=1",
                Some(&tok_search),
                None,
                &[],
                b"",
            )
            .await
        });

        // Wait until mock sense.sock has received the embedding request.
        timeout(Duration::from_secs(3), started_rx)
            .await
            .expect("sense request did not start")
            .unwrap();

        // Concurrent GET /now MUST succeed immediately without waiting on sense.sock!
        let (st, _, _) = timeout(
            Duration::from_secs(2),
            http_call(addr, "GET", "/now", Some(&tok.token), None, &[], b""),
        )
        .await
        .expect("GET /now blocked behind sense.sock IPC");
        assert_eq!(st, 200);

        // Release sense.sock and verify search completes cleanly.
        release_tx.send(()).unwrap();
        let (st, _, body) = search_task.await.unwrap();
        assert_eq!(st, 200);
        let j: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(j["meaning_status"], "ok");
        assert_eq!(j["count"], 1);
        sense_thread.join().unwrap();

        // Also verify hybrid mode with limit=1 never returns more than 1 item.
        let (st, _, body) = http_call(
            addr,
            "GET",
            "/search?q=invoice&mode=hybrid&limit=1",
            Some(&tok.token),
            None,
            &[],
            b"",
        )
        .await;
        assert_eq!(st, 200);
        let hj: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(hj["count"], 1);

        tx.send_replace(true);
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn handful_batch_create_expand_replay_and_invalid_role() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(FakeClock::new(1_766_700_000_000));
        let mut store = ShelfStore::open(
            &StoreConfig::new(dir.path().to_path_buf()),
            DeviceId::new("box"),
        )
        .unwrap();
        let tok = store
            .create_inbox_token("Handful Phone", InboxTokenScope::ReadWrite, clock.as_ref())
            .unwrap();
        let (addr, tx, handle) = spawn_test_server(dir.path(), Arc::clone(&clock)).await;

        // 1. handful: true on a single non-batch clip is rejected with 400.
        let (st, _, body) = http_call(
            addr,
            "POST",
            "/clip",
            Some(&tok.token),
            Some("application/json"),
            &[],
            json!({ "text": "solo clip", "handful": true })
                .to_string()
                .as_bytes(),
        )
        .await;
        assert_eq!(st, 400);
        assert!(String::from_utf8_lossy(&body).contains("handful requires an items[] batch"));

        // 2. Invalid role rejects atomically with 400 and stores ZERO clips.
        let bad_batch = json!({
            "handful": true,
            "title": "Bad bundle",
            "items": [
                { "text": "should-never-be-stored-log", "role": "log" },
                { "text": "should-never-be-stored-bad", "role": "invalid role!" }
            ]
        })
        .to_string();
        let (st, _, _) = http_call(
            addr,
            "POST",
            "/clip",
            Some(&tok.token),
            Some("application/json"),
            &[],
            bad_batch.as_bytes(),
        )
        .await;
        assert_eq!(st, 400);

        let (st, _, now_body) =
            http_call(addr, "GET", "/now", Some(&tok.token), None, &[], b"").await;
        assert_eq!(st, 200);
        assert!(serde_json::from_slice::<Value>(&now_body).unwrap()["item"].is_null());

        // 3. Valid Handful batch with title, roles, and PNG screenshot.
        let png_b64 = BASE64_STANDARD.encode(tiny_png());
        let good_batch = json!({
            "handful": true,
            "title": "Bug capture",
            "items": [
                { "text": "panic: index out of bounds", "role": "Log" },
                { "base64": png_b64, "mime": "image/png", "title": "Failure screen", "role": "screenshot" }
            ]
        })
        .to_string();
        let (st, _, body1) = http_call(
            addr,
            "POST",
            "/clip",
            Some(&tok.token),
            Some("application/json"),
            &[("X-Shelf-Idempotency-Key", "hf-key-1")],
            good_batch.as_bytes(),
        )
        .await;
        assert_eq!(st, 201);
        let j1: Value = serde_json::from_slice(&body1).unwrap();
        assert_eq!(j1["count"], 2);
        assert_eq!(j1["deduplicated"], false);
        let handful_id = j1["handful"]["item"]["id"].as_str().unwrap().to_owned();
        let log_id = j1["items"][0]["item"]["id"].as_str().unwrap().to_owned();
        let shot_id = j1["items"][1]["item"]["id"].as_str().unwrap().to_owned();
        assert_eq!(j1["handful"]["item"]["title"], "Bug capture");
        let summary_text = j1["handful"]["item"]["text"].as_str().unwrap();
        assert!(summary_text.contains("Handful: Bug capture"));
        assert!(summary_text.contains("[log]"));
        assert!(summary_text.contains("[screenshot]"));
        assert_eq!(j1["handful"]["members"].as_array().unwrap().len(), 2);
        assert_eq!(j1["handful"]["members"][0]["item_id"], log_id);
        assert_eq!(j1["handful"]["members"][0]["role"], "log");
        assert_eq!(j1["handful"]["members"][1]["item_id"], shot_id);
        assert_eq!(j1["handful"]["members"][1]["role"], "screenshot");

        // Stored Handful clip carries both plain-text summary and HANDFUL_UTI manifest.
        let stored_hf = store
            .get_item(ItemId::from_str(&handful_id).unwrap())
            .unwrap()
            .unwrap();
        assert!(
            stored_hf
                .representations
                .iter()
                .any(|r| r.uti == PLAIN_TEXT)
        );
        assert!(
            stored_hf
                .representations
                .iter()
                .any(|r| r.uti == HANDFUL_UTI)
        );

        // 4. Idempotent replay returns 200 and the exact same Handful ID.
        let (st, _, body2) = http_call(
            addr,
            "POST",
            "/clip",
            Some(&tok.token),
            Some("application/json"),
            &[("X-Shelf-Idempotency-Key", "hf-key-1")],
            good_batch.as_bytes(),
        )
        .await;
        assert_eq!(st, 200);
        let j2: Value = serde_json::from_slice(&body2).unwrap();
        assert_eq!(j2["deduplicated"], true);
        assert_eq!(j2["handful"]["item"]["id"], handful_id);

        // Replaying with the same batch key but a different title returns 409 Conflict.
        let renamed_batch = json!({
            "handful": true,
            "title": "Different title",
            "items": [
                { "text": "panic: index out of bounds", "role": "Log" },
                { "base64": png_b64, "mime": "image/png", "title": "Failure screen", "role": "screenshot" }
            ]
        })
        .to_string();
        let (st, _, _) = http_call(
            addr,
            "POST",
            "/clip",
            Some(&tok.token),
            Some("application/json"),
            &[("X-Shelf-Idempotency-Key", "hf-key-1")],
            renamed_batch.as_bytes(),
        )
        .await;
        assert_eq!(st, 409);

        // 5. GET /item/:id expands handful_members in order.
        let (st, _, detail_body) = http_call(
            addr,
            "GET",
            &format!("/item/{handful_id}"),
            Some(&tok.token),
            None,
            &[],
            b"",
        )
        .await;
        assert_eq!(st, 200);
        let dj: Value = serde_json::from_slice(&detail_body).unwrap();
        let members = dj["handful_members"].as_array().unwrap();
        assert_eq!(members.len(), 2);
        assert_eq!(members[0]["item_id"], log_id);
        assert_eq!(members[0]["role"], "log");
        assert_eq!(members[0]["status"], "ok");
        assert_eq!(members[0]["item"]["kind"], "text");
        assert_eq!(
            members[0]["item"]["preview_text"],
            "panic: index out of bounds"
        );
        assert_eq!(members[0]["item"]["source_app"], "Handful Phone");
        assert_eq!(members[1]["item_id"], shot_id);
        assert_eq!(members[1]["role"], "screenshot");
        assert_eq!(members[1]["status"], "ok");
        assert_eq!(members[1]["item"]["kind"], "image");
        assert_eq!(members[1]["item"]["mime"], "image/png");
        assert_eq!(members[1]["item"]["title"], "Failure screen");

        // 6. Duplicate identical items in one batch deduplicate member IDs preserving first role.
        let dup_batch = json!({
            "handful": true,
            "title": "Deduped",
            "items": [
                { "text": "repeated line", "role": "log" },
                { "text": "repeated line", "role": "diff" }
            ]
        })
        .to_string();
        let (st, _, dup_body) = http_call(
            addr,
            "POST",
            "/clip",
            Some(&tok.token),
            Some("application/json"),
            &[],
            dup_batch.as_bytes(),
        )
        .await;
        assert_eq!(st, 201);
        let dup_json: Value = serde_json::from_slice(&dup_body).unwrap();
        let dup_members = dup_json["handful"]["members"].as_array().unwrap();
        assert_eq!(dup_members.len(), 1);
        assert_eq!(dup_members[0]["role"], "log");

        // 7. Erasing a member makes GET /item/:id report status "missing" with no item payload.
        let report = store
            .erase_item(ItemId::from_str(&shot_id).unwrap(), clock.as_ref())
            .unwrap();
        assert_eq!(report.erased, 1);
        let (st, _, detail_after_erase) = http_call(
            addr,
            "GET",
            &format!("/item/{handful_id}"),
            Some(&tok.token),
            None,
            &[],
            b"",
        )
        .await;
        assert_eq!(st, 200);
        let ej: Value = serde_json::from_slice(&detail_after_erase).unwrap();
        let emembers = ej["handful_members"].as_array().unwrap();
        assert_eq!(emembers[0]["status"], "ok");
        assert_eq!(emembers[1]["item_id"], shot_id);
        assert_eq!(emembers[1]["status"], "missing");
        assert!(emembers[1].get("item").is_none());

        tx.send_replace(true);
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn handful_expand_enforces_token_retention_window() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(FakeClock::new(1_766_700_000_000));
        let mut store = ShelfStore::open(
            &StoreConfig::new(dir.path().to_path_buf()),
            DeviceId::new("box"),
        )
        .unwrap();
        let phone_tok = store
            .create_inbox_token("Phone 24h", InboxTokenScope::ReadWrite, clock.as_ref())
            .unwrap();
        let archive_tok = store
            .create_inbox_token_with_options(
                "Archive Phone",
                InboxTokenScope::ReadWrite,
                Some(vec![
                    InboxCapability::NowRead,
                    InboxCapability::SearchRead,
                    InboxCapability::ArchiveRead,
                ]),
                None,
                clock.as_ref(),
            )
            .unwrap();

        let old_secret = "ancient-handful-secret-do-not-leak";
        let old_id = store_text(&mut store, clock.as_ref(), old_secret, false, false, None);

        // Advance past the default 24h retention window.
        clock.advance(25 * 3_600 * 1_000);
        let fresh_id = store_text(&mut store, clock.as_ref(), "fresh note", false, false, None);

        let manifest = HandfulManifest::new(
            Some("Mixed age".to_owned()),
            vec![
                HandfulMember {
                    item_id: old_id,
                    role: Some("log".to_owned()),
                },
                HandfulMember {
                    item_id: fresh_id,
                    role: Some("url".to_owned()),
                },
            ],
        )
        .unwrap();
        let manifest_json = manifest.to_json_bytes().unwrap();
        let old_short = short_id(old_id);
        let fresh_short = short_id(fresh_id);
        // Simulate a legacy Handful whose baked plain text still contained raw member secrets.
        let legacy_plain_text = format!(
            "Handful: Mixed age (2 items)\n1. [log] {old_short} - {old_secret}\n2. [url] {fresh_short} - fresh note\n"
        );
        let res = ingest_clipboard_items_with_provenance(
            &mut store,
            &[vec![
                RawRepresentation {
                    uti: PLAIN_TEXT.to_owned(),
                    bytes: legacy_plain_text.into_bytes(),
                },
                RawRepresentation {
                    uti: HANDFUL_UTI.to_owned(),
                    bytes: manifest_json,
                },
            ]],
            None,
            &PrivacyPolicy::default(),
            &DeviceId::new("box"),
            clock.as_ref(),
            &IngestMeta {
                options: &IngestOptions {
                    title_override: Some("Mixed age".to_owned()),
                    mark_saved: true,
                    bypass_privacy_policy: true,
                    ..Default::default()
                },
                actor: None,
                provenance: None,
            },
        )
        .unwrap();
        let IngestOutcome::Stored {
            item: handful_item, ..
        } = res
        else {
            panic!("expected stored handful item");
        };
        let handful_id = handful_item.id;

        let (addr, tx, handle) = spawn_test_server(dir.path(), Arc::clone(&clock)).await;

        // 24h token sees outside_window for old unsaved member and zero leaked content anywhere
        // in the entire JSON response (including synthesised `text` and `preview_text`).
        let (st, _, body) = http_call(
            addr,
            "GET",
            &format!("/item/{handful_id}"),
            Some(&phone_tok.token),
            None,
            &[],
            b"",
        )
        .await;
        assert_eq!(st, 200);
        let raw_text = String::from_utf8_lossy(&body);
        assert!(!raw_text.contains(old_secret));
        let pj: Value = serde_json::from_slice(&body).unwrap();
        assert!(!pj["text"].as_str().unwrap().contains(old_secret));
        assert!(!pj["preview_text"].as_str().unwrap().contains(old_secret));
        assert!(pj["text"].as_str().unwrap().contains("outside_window"));
        let pmembers = pj["handful_members"].as_array().unwrap();
        assert_eq!(pmembers.len(), 2);
        assert_eq!(pmembers[0]["item_id"], old_id.to_string());
        assert_eq!(pmembers[0]["role"], "log");
        assert_eq!(pmembers[0]["status"], "outside_window");
        assert!(pmembers[0].get("item").is_none());
        assert_eq!(pmembers[1]["item_id"], fresh_id.to_string());
        assert_eq!(pmembers[1]["status"], "ok");
        assert_eq!(pmembers[1]["item"]["preview_text"], "fresh note");

        // archive:read token sees both members as ok with content.
        let (st, _, abody) = http_call(
            addr,
            "GET",
            &format!("/item/{handful_id}"),
            Some(&archive_tok.token),
            None,
            &[],
            b"",
        )
        .await;
        assert_eq!(st, 200);
        let aj: Value = serde_json::from_slice(&abody).unwrap();
        let amembers = aj["handful_members"].as_array().unwrap();
        assert_eq!(amembers[0]["status"], "ok");
        assert_eq!(amembers[0]["item"]["preview_text"], old_secret);
        assert_eq!(amembers[1]["status"], "ok");

        tx.send_replace(true);
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn handful_append_conflict_leaves_zero_partial_writes() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(FakeClock::new(1_766_700_000_000));
        let mut store = ShelfStore::open(
            &StoreConfig::new(dir.path().to_path_buf()),
            DeviceId::new("box"),
        )
        .unwrap();
        let tok = store
            .create_inbox_token("Append Phone", InboxTokenScope::ReadWrite, clock.as_ref())
            .unwrap();
        let (addr, tx, handle) = spawn_test_server(dir.path(), Arc::clone(&clock)).await;

        let one_member = json!({
            "handful": true,
            "title": "Single bundle",
            "items": [
                { "text": "first member", "role": "log" }
            ]
        })
        .to_string();

        let (st, _, b1) = http_call(
            addr,
            "POST",
            "/clip",
            Some(&tok.token),
            Some("application/json"),
            &[("X-Shelf-Idempotency-Key", "k-append")],
            one_member.as_bytes(),
        )
        .await;
        assert_eq!(st, 201);
        let j1: Value = serde_json::from_slice(&b1).unwrap();
        let hf_id = j1["handful"]["item"]["id"].as_str().unwrap().to_owned();

        // Identical replay returns 200 with the same Handful ID.
        let (st, _, b2) = http_call(
            addr,
            "POST",
            "/clip",
            Some(&tok.token),
            Some("application/json"),
            &[("X-Shelf-Idempotency-Key", "k-append")],
            one_member.as_bytes(),
        )
        .await;
        assert_eq!(st, 200);
        let j2: Value = serde_json::from_slice(&b2).unwrap();
        assert_eq!(j2["deduplicated"], true);
        assert_eq!(j2["handful"]["item"]["id"], hf_id);

        // Appending a 2nd member under the same key returns 409 and stores zero new clips.
        let two_members = json!({
            "handful": true,
            "title": "Single bundle",
            "items": [
                { "text": "first member", "role": "log" },
                { "text": "appended-phantom-member", "role": "note" }
            ]
        })
        .to_string();
        let (st, _, _) = http_call(
            addr,
            "POST",
            "/clip",
            Some(&tok.token),
            Some("application/json"),
            &[("X-Shelf-Idempotency-Key", "k-append")],
            two_members.as_bytes(),
        )
        .await;
        assert_eq!(st, 409);

        let (st, _, sb) = http_call(
            addr,
            "GET",
            "/search?q=appended-phantom-member",
            Some(&tok.token),
            None,
            &[],
            b"",
        )
        .await;
        assert_eq!(st, 200);
        let sj: Value = serde_json::from_slice(&sb).unwrap();
        assert_eq!(sj["count"], 0);

        tx.send_replace(true);
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn handful_128_char_idempotency_key_and_hidden_member_replay() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(FakeClock::new(1_766_700_000_000));
        let mut store = ShelfStore::open(
            &StoreConfig::new(dir.path().to_path_buf()),
            DeviceId::new("box"),
        )
        .unwrap();
        let tok = store
            .create_inbox_token("LongKey Phone", InboxTokenScope::ReadWrite, clock.as_ref())
            .unwrap();
        let (addr, tx, handle) = spawn_test_server(dir.path(), Arc::clone(&clock)).await;

        let max_key = "x".repeat(128);
        let payload = json!({
            "handful": true,
            "title": "Max key bundle",
            "items": [
                { "text": "member alpha", "role": "log" },
                { "text": "member beta", "role": "note" }
            ]
        })
        .to_string();

        let (st, _, b1) = http_call(
            addr,
            "POST",
            "/clip",
            Some(&tok.token),
            Some("application/json"),
            &[("X-Shelf-Idempotency-Key", &max_key)],
            payload.as_bytes(),
        )
        .await;
        assert_eq!(st, 201);
        let j1: Value = serde_json::from_slice(&b1).unwrap();
        let hf_id = j1["handful"]["item"]["id"].as_str().unwrap().to_owned();
        let alpha_id = j1["items"][0]["item"]["id"].as_str().unwrap().to_owned();

        // Hide one member and verify identical replay still returns 200 (never 409).
        assert!(
            store
                .hide_item(ItemId::from_str(&alpha_id).unwrap(), clock.as_ref())
                .unwrap()
        );
        let (st, _, b2) = http_call(
            addr,
            "POST",
            "/clip",
            Some(&tok.token),
            Some("application/json"),
            &[("X-Shelf-Idempotency-Key", &max_key)],
            payload.as_bytes(),
        )
        .await;
        assert_eq!(st, 200);
        let j2: Value = serde_json::from_slice(&b2).unwrap();
        assert_eq!(j2["deduplicated"], true);
        assert_eq!(j2["handful"]["item"]["id"], hf_id);
        assert_eq!(j2["items"][0]["item"]["status"], "unavailable");

        tx.send_replace(true);
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn duplicate_intra_batch_item_idempotency_keys_rejected_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(FakeClock::new(1_766_700_000_000));
        let mut store = ShelfStore::open(
            &StoreConfig::new(dir.path().to_path_buf()),
            DeviceId::new("box"),
        )
        .unwrap();
        let tok = store
            .create_inbox_token("DupKey Phone", InboxTokenScope::ReadWrite, clock.as_ref())
            .unwrap();
        let (addr, tx, handle) = spawn_test_server(dir.path(), Arc::clone(&clock)).await;

        let bad_batch = json!({
            "handful": true,
            "items": [
                { "text": "dup-never-stored-1", "idempotency_key": "same-item-key" },
                { "text": "dup-never-stored-2", "idempotency_key": "same-item-key" }
            ]
        })
        .to_string();
        let (st, _, _) = http_call(
            addr,
            "POST",
            "/clip",
            Some(&tok.token),
            Some("application/json"),
            &[],
            bad_batch.as_bytes(),
        )
        .await;
        assert!(st == 400 || st == 409, "unexpected status {st}");

        let (st, _, now_body) =
            http_call(addr, "GET", "/now", Some(&tok.token), None, &[], b"").await;
        assert_eq!(st, 200);
        assert!(serde_json::from_slice::<Value>(&now_body).unwrap()["item"].is_null());

        tx.send_replace(true);
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn write_only_token_replays_return_200() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(FakeClock::new(1_766_700_000_000));
        let mut store = ShelfStore::open(
            &StoreConfig::new(dir.path().to_path_buf()),
            DeviceId::new("box"),
        )
        .unwrap();
        let wo = store
            .create_inbox_token(
                "WriteOnly Replay",
                InboxTokenScope::WriteOnly,
                clock.as_ref(),
            )
            .unwrap();
        let (addr, tx, handle) = spawn_test_server(dir.path(), Arc::clone(&clock)).await;

        // Single clip replay.
        let (st, _, _) = http_call(
            addr,
            "POST",
            "/clip",
            Some(&wo.token),
            Some("text/plain"),
            &[("X-Shelf-Idempotency-Key", "wo-single-1")],
            b"write-only single payload",
        )
        .await;
        assert_eq!(st, 201);
        let (st, _, rb) = http_call(
            addr,
            "POST",
            "/clip",
            Some(&wo.token),
            Some("text/plain"),
            &[("X-Shelf-Idempotency-Key", "wo-single-1")],
            b"write-only single payload",
        )
        .await;
        assert_eq!(st, 200);
        let rj: Value = serde_json::from_slice(&rb).unwrap();
        assert_eq!(rj["deduplicated"], true);

        // Handful batch replay.
        let batch = json!({
            "handful": true,
            "title": "WO bundle",
            "items": [
                { "text": "wo item one", "role": "log" },
                { "text": "wo item two", "role": "note" }
            ]
        })
        .to_string();
        let (st, _, b1) = http_call(
            addr,
            "POST",
            "/clip",
            Some(&wo.token),
            Some("application/json"),
            &[("X-Shelf-Idempotency-Key", "wo-batch-1")],
            batch.as_bytes(),
        )
        .await;
        assert_eq!(st, 201);
        let j1: Value = serde_json::from_slice(&b1).unwrap();
        let hf_id = j1["handful"]["item"]["id"].as_str().unwrap().to_owned();

        let (st, _, b2) = http_call(
            addr,
            "POST",
            "/clip",
            Some(&wo.token),
            Some("application/json"),
            &[("X-Shelf-Idempotency-Key", "wo-batch-1")],
            batch.as_bytes(),
        )
        .await;
        assert_eq!(st, 200);
        let j2: Value = serde_json::from_slice(&b2).unwrap();
        assert_eq!(j2["deduplicated"], true);
        assert_eq!(j2["handful"]["item"]["id"], hf_id);

        // Conflicting batch replay returns 409 even for WriteOnly tokens.
        let conflict_batch = json!({
            "handful": true,
            "title": "WO bundle",
            "items": [
                { "text": "wo item one", "role": "log" },
                { "text": "wo item two", "role": "note" },
                { "text": "wo item three", "role": "diff" }
            ]
        })
        .to_string();
        let (st, _, _) = http_call(
            addr,
            "POST",
            "/clip",
            Some(&wo.token),
            Some("application/json"),
            &[("X-Shelf-Idempotency-Key", "wo-batch-1")],
            conflict_batch.as_bytes(),
        )
        .await;
        assert_eq!(st, 409);

        tx.send_replace(true);
        handle.await.unwrap();
    }
}
