//! Token authorization helpers, per-token rate limiting, privacy-safe audit logging,
//! HTTP security headers, response builders, and strict query-string parsing.

use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;

use http::header::{
    CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, HeaderName, HeaderValue, REFERRER_POLICY,
    WWW_AUTHENTICATE, X_CONTENT_TYPE_OPTIONS, X_FRAME_OPTIONS,
};
use http::{Method, Response, StatusCode};
use hyper::body::Bytes;
use serde_json::{Value, json};
use shelf_protocol::{ContentKind, ItemId};
use shelf_store::{InboxCapability, InboxTokenRecord};

use super::{InboxBody, InboxState, full_body};

/// General per-token rate limit: `120` requests per `60 s` (burst `40`).
const GENERAL_RATE_PER_MIN: f64 = 120.0;
const GENERAL_RATE_BURST: f64 = 40.0;
/// Stricter per-token rate limit for `POST /trigger`: `10` requests per `60 s` (burst `5`).
const TRIGGER_RATE_PER_MIN: f64 = 10.0;
const TRIGGER_RATE_BURST: f64 = 5.0;
/// Maximum tracked per-token rate-limit buckets before evicting stale entries.
const MAX_RATE_BUCKETS: usize = 256;

const STRICT_HTML_CSP: &str = "default-src 'none'; script-src 'self'; worker-src 'self'; style-src 'self'; img-src 'self' blob:; connect-src 'self'; manifest-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'";

#[derive(Debug, Clone)]
pub(super) struct RateBucket {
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
pub(super) struct RateLimiters {
    general: HashMap<String, RateBucket>,
    trigger: HashMap<String, RateBucket>,
}

impl RateLimiters {
    pub(super) fn check(
        &mut self,
        token_id: &str,
        now_ms: u64,
        is_trigger: bool,
    ) -> Result<(), u64> {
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

pub(super) fn extract_bearer(header: Option<&HeaderValue>) -> Option<String> {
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

pub(super) fn can_read_items(token: &InboxTokenRecord) -> bool {
    token.has_capability(InboxCapability::NowRead)
        || token.has_capability(InboxCapability::SearchRead)
}

pub(super) fn recent_or_saved_cutoff(token: &InboxTokenRecord, now_ms: u64) -> Option<u64> {
    token
        .effective_max_age_secs()
        .map(|secs| now_ms.saturating_sub(secs.saturating_mul(1_000)))
}

pub(super) fn tighten_cutoff(existing: Option<u64>, required: Option<u64>) -> Option<u64> {
    match (existing, required) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    }
}

pub(super) fn route_template(method: &Method, path: &str) -> &'static str {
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

pub(super) fn audit_item_id_for_route(path: &str) -> Option<ItemId> {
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

pub(super) fn record_audit_sync(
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

pub(super) async fn record_audit(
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

pub(super) fn apply_security_headers(headers: &mut http::HeaderMap, is_html: bool) {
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

pub(super) fn static_response(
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

pub(super) fn json_response(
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

pub(super) fn empty_no_content(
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

pub(super) fn unauthorized(msg: &str) -> Response<InboxBody> {
    json_response(
        StatusCode::UNAUTHORIZED,
        &json!({ "error": "unauthorized", "message": msg }),
        &[(
            WWW_AUTHENTICATE,
            HeaderValue::from_static("Bearer realm=\"shelf-inbox\""),
        )],
    )
}

pub(super) fn forbidden(token: &InboxTokenRecord, msg: &str) -> Response<InboxBody> {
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

pub(super) fn bad_request(msg: &str) -> Response<InboxBody> {
    json_response(
        StatusCode::BAD_REQUEST,
        &json!({ "error": "bad_request", "message": msg }),
        &[],
    )
}

pub(super) fn not_found_json(msg: &str) -> Response<InboxBody> {
    json_response(
        StatusCode::NOT_FOUND,
        &json!({ "error": "not_found", "message": msg }),
        &[],
    )
}

pub(super) fn internal_error(context: &str, err: &dyn std::fmt::Display) -> Response<InboxBody> {
    eprintln!("shelf inbox: {context} failed: {err}");
    json_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        &json!({ "error": "internal_error", "message": "internal server error" }),
        &[],
    )
}

pub(super) fn parse_query_params(raw: &str) -> Result<HashMap<String, String>, String> {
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

pub(super) fn percent_decode(input: &str) -> Result<String, String> {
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
