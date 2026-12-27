//! F7 Stage 2 phone inbox HTTP server (`shelf inbox`), fine-grained device tokens, privacy-safe
//! audit logs, target-owned handoff offers, hybrid/meaning search, and metadata-only SSE push.
//!
//! Binds strictly to loopback by default (`127.0.0.1:47832`) for use behind `tailscale serve`
//! HTTPS on the always-on Linux box (or `adb reverse` for local Android testing). Phone tokens
//! are scoped with explicit capabilities and default to a 24-hour window on unsaved clips unless
//! `archive:read` is granted. They can never delete clips, alter settings, or write the host's
//! live clipboard directly.

mod auth;
mod multipart;
mod projection;
mod routes;
mod sse;
#[cfg(test)]
mod tests;

use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use http::header::{ACCEPT, ALLOW, AUTHORIZATION, HeaderName, HeaderValue, RETRY_AFTER};
use http::{Method, Request, Response, StatusCode};
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use serde::Serialize;
use serde_json::{Value, json};
use shelf_core::{Clock, SystemClock, WireErrorCode};
use shelf_protocol::{DeviceId, ItemId};
use shelf_store::{
    InboxAuditEntry, InboxCapability, InboxTokenRecord, InboxTokenScope, PublicTriggerListener,
    RevokeInboxOutcome, ShelfStore, StoreConfig, VectorIndex, validate_token_name,
};
use tokio::net::TcpListener;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, broadcast, watch};
use tokio::time::timeout;

use crate::ipc::{
    ShelfNotifyEvent, SubscribeOutcome, SubscribeRequest, notify_listener,
    subscribe_events_cancellable,
};
use crate::ops::CmdError;

use self::auth::{
    RateLimiters, audit_item_id_for_route, bad_request, can_read_items, extract_bearer, forbidden,
    internal_error, json_response, not_found_json, parse_query_params, record_audit,
    route_template, static_response, unauthorized,
};
use self::multipart::validate_base_url;
use self::routes::{
    handle_get_handoff, handle_item_detail, handle_item_raw, handle_item_thumb, handle_now,
    handle_post_clip, handle_post_handoff, handle_search, handle_trigger,
};
use self::sse::handle_events;

/// Default loopback bind address (`shelf-sync` uses `47831`; inbox uses `47832`).
pub use shelf_store::DEFAULT_INBOX_PORT;
/// Hard cap on concurrent non-SSE HTTP connections accepted by `shelf inbox serve`.
const MAX_CONCURRENT_CONNS: usize = 32;
/// Dedicated cap on concurrent long-lived SSE `GET /events` streams.
const MAX_SSE_CONNS: usize = 8;
/// Hard cap on simultaneous `POST /clip` uploads being buffered in RAM.
const MAX_CONCURRENT_UPLOADS: usize = 4;
/// Maximum time allowed to receive HTTP request headers on a connection.
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum time allowed to stream a request body.
pub(super) const BODY_READ_TIMEOUT: Duration = Duration::from_secs(30);
/// Hard lifetime ceiling for one non-SSE HTTP connection so stalled TCP readers release permits.
const CONNECTION_MAX_LIFETIME: Duration = Duration::from_secs(120);
/// Maximum HTTP header block size (`16 KiB`).
const MAX_HEADER_BYTES: usize = 16 * 1024;
/// Maximum per-connection HTTP read buffer size (`32 KiB`).
const MAX_CONN_BUF_BYTES: usize = 32 * 1024;
/// Maximum raw UTF-8 text payload accepted by `POST /clip` (`text/plain`).
pub(super) const MAX_TEXT_BODY_BYTES: usize = 1024 * 1024;
/// Maximum raw binary/image payload accepted by `POST /clip` (`16 MiB`).
pub(super) const MAX_MEDIA_BODY_BYTES: usize = 16 * 1024 * 1024;
/// Maximum `multipart/form-data` payload size (`16 MiB` image + `256 KiB` form framing/fields).
pub(super) const MAX_MULTIPART_BODY_BYTES: usize = MAX_MEDIA_BODY_BYTES + 256 * 1024;
/// Maximum size for any single non-file `multipart/form-data` text field (`64 KiB`).
pub(super) const MAX_MULTIPART_FIELD_BYTES: usize = 64 * 1024;
/// Maximum number of parts allowed in a single `multipart/form-data` body.
pub(super) const MAX_MULTIPART_PARTS: usize = 16;
/// Maximum JSON request body size (large enough for a 16 MiB base64 payload + fields).
pub(super) const MAX_JSON_BODY_BYTES: usize = 24 * 1024 * 1024;
/// Maximum items accepted in a single JSON batch `POST /clip` request.
pub(super) const MAX_BATCH_ITEMS: usize = 12;
/// Maximum JSON body size for lightweight control endpoints (`POST /trigger`, `POST /handoff`).
pub(super) const MAX_CONTROL_BODY_BYTES: usize = 16 * 1024;
/// Maximum inline UTF-8 text bytes returned in `GET /now`.
pub(super) const NOW_INLINE_TEXT_BYTES: usize = 64 * 1024;
/// Maximum inline UTF-8 text bytes returned in `GET /item/:id` and `GET /now?format=text`.
pub(super) const ITEM_INLINE_TEXT_BYTES: usize = 1024 * 1024;
/// Minimum interval between updating `last_used_at_ms` on an inbox token (`60 s`).
const TOUCH_INTERVAL_MS: u64 = 60_000;
/// Lean SQLite page cache for the long-lived inbox server (matches `SyncNode`).
const INBOX_SQLITE_CACHE_KIB: u32 = 512;
/// Maximum search results returned per page.
pub(super) const MAX_SEARCH_LIMIT: usize = 50;
/// Default search results returned per page.
pub(super) const DEFAULT_SEARCH_LIMIT: usize = 25;
/// Maximum audit rows returned by `shelf inbox audit`.
const MAX_AUDIT_LIMIT: usize = 2_000;
/// Default audit rows returned by `shelf inbox audit`.
const DEFAULT_AUDIT_LIMIT: usize = 50;
/// Maximum accepted title length on `POST /clip`.
pub(super) const MAX_TITLE_CHARS: usize = 200;
/// Maximum accepted source URL length on `POST /clip`.
pub(super) const MAX_URL_BYTES: usize = 2048;
/// Maximum accepted `detail` character length on `POST /trigger`.
pub(super) const MAX_TRIGGER_DETAIL_CHARS: usize = 512;
/// Cached `VectorIndex` idle lifetime before eviction and OS heap trim (`60 s`).
const VECTOR_IDLE_EVICT_MS: u64 = 60_000;
/// Interval at which the background idle reaper checks `VectorIndex` staleness (`30 s`).
const VECTOR_REAPER_INTERVAL: Duration = Duration::from_secs(30);
/// Bounded timeout for sending best-effort desktop notifications over `shelf.sock`.
const NOTIFY_LISTENER_TIMEOUT: Duration = Duration::from_secs(2);
/// Maximum prefix bytes scanned for a multipart part's header/body separator (`8 KiB`).
pub(super) const MAX_MULTIPART_HEADER_BYTES: usize = 8 * 1024;

/// Allowlisted neutral trigger actions accepted by `POST /trigger`.
pub(super) const ALLOWED_TRIGGER_ACTIONS: &[&str] = &[
    "ask_agent",
    "summarise",
    "translate",
    "explain",
    "extract",
    "quick_action",
    "handful_ready",
];

const UI_HTML: &str = include_str!("../inbox_ui.html");
const UI_CSS: &str = include_str!("../inbox_ui.css");
const UI_JS: &str = include_str!("../inbox_ui.js");
const UI_SW_JS: &str = include_str!("../inbox_sw.js");
const UI_MANIFEST: &str = include_str!("../inbox_manifest.json");
const UI_ICON_SVG: &str = include_str!("../inbox_icon.svg");

pub(super) type InboxBody = BoxBody<Bytes, Infallible>;

pub(super) fn full_body(bytes: impl Into<Bytes>) -> InboxBody {
    Full::new(bytes.into()).boxed()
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
        "usage: shelf inbox <serve [--bind ADDR] [--public-url HTTPS_URL | --clear-public-url] [--allow-insecure-http] [--duration-secs N] | token <create|list|revoke> | audit [--token ID] [--limit N] | handoff [list [--to DEVICE] [--all]]>",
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

pub(super) fn persist_bound_inbox_settings(
    store: &ShelfStore,
    public_url: Option<&str>,
    clear_public_url: bool,
    bound_port: u16,
) -> Result<(), shelf_store::StoreError> {
    if clear_public_url {
        store.set_inbox_public_url(None)?;
    } else if let Some(url) = public_url {
        store.set_inbox_public_url(Some(url))?;
    }
    store.set_inbox_listen_port(Some(bound_port))?;
    Ok(())
}

pub(super) fn run_serve(
    data_dir: &Path,
    device_id: &DeviceId,
    args: &[String],
) -> Result<Value, CmdError> {
    let mut bind = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), DEFAULT_INBOX_PORT);
    let mut public_url: Option<String> = None;
    let mut clear_public_url = false;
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
            "--public-url" => {
                i += 1;
                let raw = args.get(i).ok_or_else(|| {
                    CmdError::new(
                        WireErrorCode::InvalidArgument,
                        "--public-url requires an https:// URL",
                    )
                })?;
                let clean = shelf_store::validate_inbox_public_url(raw).ok_or_else(|| {
                    CmdError::new(
                        WireErrorCode::InvalidArgument,
                        "--public-url must be a valid https:// base URL without credentials, query, or fragment",
                    )
                })?;
                public_url = Some(clean);
            }
            "--clear-public-url" => {
                clear_public_url = true;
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

    if public_url.is_some() && clear_public_url {
        return Err(CmdError::new(
            WireErrorCode::InvalidArgument,
            "--public-url and --clear-public-url cannot be used together",
        ));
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
        // Persist URL and actually bound port strictly after bind succeeds so failed starts
        // never corrupt SQLite state for an already-running instance.
        {
            let guard = state
                .store
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            persist_bound_inbox_settings(
                &guard,
                public_url.as_deref(),
                clear_public_url,
                local_addr.port(),
            )?;
        }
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
    pub(super) upload_permits: Arc<Semaphore>,
    pub(super) sse_permits: Arc<Semaphore>,
    rate_limiters: Mutex<RateLimiters>,
    vector_cache: Mutex<Option<CachedVectorIndex>>,
    needs_heap_trim: AtomicBool,
    pub(super) event_wake_tx: broadcast::Sender<()>,
    pub(super) sense_socket: Option<PathBuf>,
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

    pub(super) fn wake_events(&self) {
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

    pub(super) fn get_or_load_vector_index(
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
            let req = SubscribeRequest {
                internal: true,
                ..SubscribeRequest::default()
            };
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

pub(super) async fn notify_listener_async(data_dir: PathBuf, event: ShelfNotifyEvent) -> bool {
    let handle = tokio::task::spawn_blocking(move || notify_listener(&data_dir, &event));
    timeout(NOTIFY_LISTENER_TIMEOUT, handle)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or(false)
}

pub(super) async fn notify_listeners_async(data_dir: PathBuf, item_ids: Vec<ItemId>) -> bool {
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
        (Method::GET, "/me") => {
            let can_trigger = token.has_capability(InboxCapability::Trigger);
            let listeners_res = if can_trigger {
                let me_state = Arc::clone(&state);
                match tokio::task::spawn_blocking(move || {
                    let store = me_state
                        .store
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let active =
                        store.list_active_trigger_listeners(None, me_state.clock.as_ref())?;
                    Ok::<Vec<PublicTriggerListener>, shelf_store::StoreError>(
                        active.iter().map(PublicTriggerListener::from).collect(),
                    )
                })
                .await
                {
                    Ok(Ok(list)) => Ok(list),
                    Ok(Err(err)) => Err(internal_error("me_listeners", &err)),
                    Err(err) => Err(internal_error("me_listeners_join", &err)),
                }
            } else {
                Ok(Vec::new())
            };
            match listeners_res {
                Ok(listeners) => json_response(
                    StatusCode::OK,
                    &json!({
                        "device": token.name,
                        "scope": token.scope,
                        "capabilities": token.effective_capabilities(),
                        "max_age_secs": token.effective_max_age_secs(),
                        "trigger_listeners": listeners,
                    }),
                    &[],
                ),
                Err(resp) => resp,
            }
        }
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
