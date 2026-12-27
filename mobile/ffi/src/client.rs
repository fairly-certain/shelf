//! Bounded, no-redirect HTTPS/SSE client for Shelf inbox-v2 using `rustls` + `aws-lc-rs` and
//! `webpki-roots`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Once};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use futures_util::StreamExt as _;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use reqwest::multipart::{Form, Part};
use reqwest::{Client, Response, redirect};
use rustls::RootCertStore;
use rustls_pki_types::CertificateDer;
use rustls_pki_types::pem::PemObject as _;
use serde_json::{Map, Value, json};
use tokio::runtime::{Builder as RuntimeBuilder, Runtime};
use tokio::sync::{Notify, mpsc};
use url::Url;

use crate::error::{MobileError, NetworkErrorKind};
use crate::formatters::sanitize_title;
use crate::models::{
    BatchClipEntry, HandoffOffer, InboxItem, MeResponse, NowResponse, PostClipResponse,
    SearchResponse, SseEvent, TriggerResponse, parse_batch_clip_response_json,
    parse_handoff_offer_json, parse_inbox_item_json, parse_me_response_json,
    parse_now_response_json, parse_post_clip_response_json, parse_search_response_json,
    parse_sse_event_json, parse_trigger_response_json,
};
use crate::pairing::{has_control_chars, has_embedded_credentials, is_loopback_host};

pub const MAX_JSON_BYTES: u64 = 4 * 1024 * 1024;
pub const MAX_THUMB_BYTES: u64 = 2 * 1024 * 1024;
pub const MAX_RAW_BYTES: u64 = 16 * 1024 * 1024;
pub const MAX_ERROR_BYTES: u64 = 64 * 1024;
pub const MAX_SSE_EVENT_BYTES: usize = 1024 * 1024;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const RPC_READ_TIMEOUT: Duration = Duration::from_secs(20);
const RPC_TOTAL_TIMEOUT: Duration = Duration::from_secs(60);
const SSE_INACTIVITY_TIMEOUT: Duration = Duration::from_secs(60);
const SSE_CALLBACK_QUEUE_CAPACITY: usize = 256;

static CRYPTO_PROVIDER_INIT: Once = Once::new();

fn ensure_crypto_provider() {
    CRYPTO_PROVIDER_INIT.call_once(|| {
        drop(rustls::crypto::aws_lc_rs::default_provider().install_default());
    });
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct RawClipData {
    pub mime: String,
    pub bytes: Vec<u8>,
}

/// Foreign callback interface receiving SSE events and terminal stream transitions.
#[uniffi::export(with_foreign)]
pub trait SseEventCallback: Send + Sync {
    fn on_open(&self);
    fn on_event(&self, event: SseEvent);
    fn on_revoked(&self);
    fn on_forbidden(&self);
    fn on_failure(&self, error: MobileError);
}

/// Cancellation token passed to blocking RPC methods so Swift/Kotlin callers can abort an
/// in-flight request immediately when a task or coroutine is cancelled.
#[derive(Debug, Default, uniffi::Object)]
pub struct RequestCancelToken {
    cancelled: AtomicBool,
    notify: Notify,
}

#[uniffi::export]
impl RequestCancelToken {
    #[uniffi::constructor]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

/// Handle controlling a running SSE stream. Dropping or calling `cancel()` shuts down the stream
/// immediately and suppresses `on_failure`.
#[derive(Debug, uniffi::Object)]
pub struct SseStreamHandle {
    cancelled: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

#[uniffi::export]
impl SseStreamHandle {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

impl Drop for SseStreamHandle {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[derive(Debug)]
struct OwnedRuntime(Option<Runtime>);

impl OwnedRuntime {
    fn new(runtime: Runtime) -> Self {
        Self(Some(runtime))
    }
}

impl std::ops::Deref for OwnedRuntime {
    type Target = Runtime;

    fn deref(&self) -> &Self::Target {
        match self.0.as_ref() {
            Some(rt) => rt,
            None => unreachable!("OwnedRuntime is only taken inside Drop"),
        }
    }
}

impl Drop for OwnedRuntime {
    fn drop(&mut self) {
        if let Some(rt) = self.0.take() {
            rt.shutdown_background();
        }
    }
}

enum SseCallbackMsg {
    Open,
    Event(SseEvent),
    Revoked,
    Forbidden,
    Failure(MobileError),
}

#[derive(Debug, uniffi::Object)]
pub struct ShelfInboxClient {
    allow_loopback_http: bool,
    rpc_client: Client,
    sse_client: Client,
    runtime: Arc<OwnedRuntime>,
}

#[uniffi::export]
impl ShelfInboxClient {
    #[uniffi::constructor]
    pub fn new(allow_loopback_http: bool) -> Result<Self, MobileError> {
        Self::new_with_extra_roots_pem(allow_loopback_http, Vec::new())
    }

    #[uniffi::constructor]
    pub fn new_with_extra_roots_pem(
        allow_loopback_http: bool,
        extra_roots_pem: Vec<u8>,
    ) -> Result<Self, MobileError> {
        let tls_config = build_tls_config(&extra_roots_pem)?;
        let rpc_client = Client::builder()
            .use_preconfigured_tls(tls_config.clone())
            .redirect(redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(RPC_READ_TIMEOUT)
            .timeout(RPC_TOTAL_TIMEOUT)
            .build()
            .map_err(|err| MobileError::network(NetworkErrorKind::Other, err.to_string()))?;
        let sse_client = Client::builder()
            .use_preconfigured_tls(tls_config)
            .redirect(redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .build()
            .map_err(|err| MobileError::network(NetworkErrorKind::Other, err.to_string()))?;
        let runtime = RuntimeBuilder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(4)
            .thread_name("shelf-mobile-ffi")
            .enable_all()
            .build()
            .map_err(|err| MobileError::network(NetworkErrorKind::Other, err.to_string()))?;

        Ok(Self {
            allow_loopback_http,
            rpc_client,
            sse_client,
            runtime: Arc::new(OwnedRuntime::new(runtime)),
        })
    }

    pub fn get_me(
        &self,
        base_url: &str,
        token: &str,
        cancel_token: Option<Arc<RequestCancelToken>>,
    ) -> Result<MeResponse, MobileError> {
        let url = self.endpoint_url(base_url, &["me"])?;
        let auth = bearer_header(token)?;
        let client = self.rpc_client.clone();
        self.run_cancellable(cancel_token, async move {
            let resp = client
                .get(url)
                .header(AUTHORIZATION, auth)
                .send()
                .await
                .map_err(map_reqwest_error)?;
            let body = read_json_response(resp).await?;
            parse_me_response_json(&body)
        })
    }

    pub fn get_now(
        &self,
        base_url: &str,
        token: &str,
        cancel_token: Option<Arc<RequestCancelToken>>,
    ) -> Result<NowResponse, MobileError> {
        let url = self.endpoint_url(base_url, &["now"])?;
        let auth = bearer_header(token)?;
        let client = self.rpc_client.clone();
        self.run_cancellable(cancel_token, async move {
            let resp = client
                .get(url)
                .header(AUTHORIZATION, auth)
                .send()
                .await
                .map_err(map_reqwest_error)?;
            let body = read_json_response(resp).await?;
            parse_now_response_json(&body)
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn search(
        &self,
        base_url: &str,
        token: &str,
        query: &str,
        kind: Option<String>,
        mode: &str,
        limit: i32,
        cursor: Option<String>,
        cancel_token: Option<Arc<RequestCancelToken>>,
    ) -> Result<SearchResponse, MobileError> {
        let mut url = self.endpoint_url(base_url, &["search"])?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("q", query);
            pairs.append_pair("mode", mode);
            pairs.append_pair("limit", &limit.to_string());
            if let Some(kind_val) = kind.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                pairs.append_pair("kind", kind_val);
            }
            if let Some(cursor_val) = cursor.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                pairs.append_pair("cursor", cursor_val);
            }
        }
        let auth = bearer_header(token)?;
        let client = self.rpc_client.clone();
        self.run_cancellable(cancel_token, async move {
            let resp = client
                .get(url)
                .header(AUTHORIZATION, auth)
                .send()
                .await
                .map_err(map_reqwest_error)?;
            let body = read_json_response(resp).await?;
            parse_search_response_json(&body)
        })
    }

    pub fn get_item(
        &self,
        base_url: &str,
        token: &str,
        item_id: &str,
        cancel_token: Option<Arc<RequestCancelToken>>,
    ) -> Result<InboxItem, MobileError> {
        let url = self.endpoint_url(base_url, &["item", item_id])?;
        let auth = bearer_header(token)?;
        let client = self.rpc_client.clone();
        self.run_cancellable(cancel_token, async move {
            let resp = client
                .get(url)
                .header(AUTHORIZATION, auth)
                .send()
                .await
                .map_err(map_reqwest_error)?;
            let body = read_json_response(resp).await?;
            parse_inbox_item_json(&body)
        })
    }

    pub fn get_thumb_bytes(
        &self,
        base_url: &str,
        token: &str,
        item_id: &str,
        cancel_token: Option<Arc<RequestCancelToken>>,
    ) -> Result<Vec<u8>, MobileError> {
        let url = self.endpoint_url(base_url, &["item", item_id, "thumb"])?;
        let auth = bearer_header(token)?;
        let client = self.rpc_client.clone();
        self.run_cancellable(cancel_token, async move {
            let resp = client
                .get(url)
                .header(AUTHORIZATION, auth)
                .send()
                .await
                .map_err(map_reqwest_error)?;
            let resp = ensure_success(resp).await?;
            read_bounded_bytes(resp, MAX_THUMB_BYTES).await
        })
    }

    pub fn get_raw_bytes(
        &self,
        base_url: &str,
        token: &str,
        item_id: &str,
        cancel_token: Option<Arc<RequestCancelToken>>,
    ) -> Result<RawClipData, MobileError> {
        let url = self.endpoint_url(base_url, &["item", item_id, "raw"])?;
        let auth = bearer_header(token)?;
        let client = self.rpc_client.clone();
        self.run_cancellable(cancel_token, async move {
            let resp = client
                .get(url)
                .header(AUTHORIZATION, auth)
                .send()
                .await
                .map_err(map_reqwest_error)?;
            let resp = ensure_success(resp).await?;
            let mime = resp
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.split(';').next())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("application/octet-stream")
                .to_string();
            let bytes = read_bounded_bytes(resp, MAX_RAW_BYTES).await?;
            Ok(RawClipData { mime, bytes })
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn post_text_clip(
        &self,
        base_url: &str,
        token: &str,
        text: &str,
        title: Option<String>,
        url_field: Option<String>,
        save: bool,
        idempotency_key: &str,
        cancel_token: Option<Arc<RequestCancelToken>>,
    ) -> Result<PostClipResponse, MobileError> {
        let endpoint = self.endpoint_url(base_url, &["clip"])?;
        let auth = bearer_header(token)?;
        let idem_header = header_value(idempotency_key, "idempotency_key")?;
        let mut payload = Map::new();
        payload.insert("text".to_string(), Value::String(text.to_string()));
        payload.insert(
            "idempotency_key".to_string(),
            Value::String(idempotency_key.to_string()),
        );
        if let Some(clean_title) = sanitize_title(title) {
            payload.insert("title".to_string(), Value::String(clean_title));
        }
        if let Some(trimmed_url) = url_field
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            payload.insert("url".to_string(), Value::String(trimmed_url.to_string()));
        }
        if save {
            payload.insert("save".to_string(), Value::Bool(true));
        }
        let body = serde_json::to_vec(&Value::Object(payload))
            .map_err(|err| MobileError::parse(err.to_string()))?;
        let client = self.rpc_client.clone();
        self.run_cancellable(cancel_token, async move {
            let resp = client
                .post(endpoint)
                .header(AUTHORIZATION, auth)
                .header("X-Shelf-Idempotency-Key", idem_header)
                .header(CONTENT_TYPE, "application/json; charset=utf-8")
                .body(body)
                .send()
                .await
                .map_err(map_reqwest_error)?;
            let text = read_json_response(resp).await?;
            parse_post_clip_response_json(&text)
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn post_image_clip(
        &self,
        base_url: &str,
        token: &str,
        bytes: Vec<u8>,
        mime: &str,
        filename: &str,
        title: Option<String>,
        url_field: Option<String>,
        idempotency_key: &str,
        cancel_token: Option<Arc<RequestCancelToken>>,
    ) -> Result<PostClipResponse, MobileError> {
        let endpoint = self.endpoint_url(base_url, &["clip"])?;
        let auth = bearer_header(token)?;
        let idem_header = header_value(idempotency_key, "idempotency_key")?;
        let clean_title = sanitize_title(title);
        let safe_filename = sanitize_filename(filename);
        let media_part = Part::bytes(bytes)
            .file_name(safe_filename)
            .mime_str(mime)
            .map_err(|err| MobileError::invalid_input(format!("Invalid MIME type: {err}")))?;
        // Server multipart parser reads the binary part under field name "media".
        let mut form = Form::new()
            .part("media", media_part)
            .text("idempotency_key", idempotency_key.to_string());
        if let Some(t) = clean_title {
            form = form.text("title", t);
        }
        if let Some(trimmed_url) = url_field
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            form = form.text("url", trimmed_url.to_string());
        }
        let client = self.rpc_client.clone();
        self.run_cancellable(cancel_token, async move {
            let resp = client
                .post(endpoint)
                .header(AUTHORIZATION, auth)
                .header("X-Shelf-Idempotency-Key", idem_header)
                .multipart(form)
                .send()
                .await
                .map_err(map_reqwest_error)?;
            let text = read_json_response(resp).await?;
            parse_post_clip_response_json(&text)
        })
    }

    pub fn post_batch_clips(
        &self,
        base_url: &str,
        token: &str,
        items: Vec<BatchClipEntry>,
        idempotency_key: &str,
        cancel_token: Option<Arc<RequestCancelToken>>,
    ) -> Result<Vec<String>, MobileError> {
        let endpoint = self.endpoint_url(base_url, &["clip"])?;
        let auth = bearer_header(token)?;
        let idem_header = header_value(idempotency_key, "idempotency_key")?;
        let mut json_items = Vec::with_capacity(items.len());
        for entry in items {
            let mut obj = Map::new();
            let (title, url_field, save) = match entry {
                BatchClipEntry::Text {
                    text,
                    title,
                    url,
                    save,
                } => {
                    obj.insert("text".to_string(), Value::String(text));
                    (title, url, save)
                }
                BatchClipEntry::Image {
                    bytes,
                    mime,
                    title,
                    url,
                    save,
                } => {
                    obj.insert(
                        "base64".to_string(),
                        Value::String(BASE64_STANDARD.encode(&bytes)),
                    );
                    obj.insert("mime".to_string(), Value::String(mime));
                    (title, url, save)
                }
            };
            if let Some(clean_title) = sanitize_title(title) {
                obj.insert("title".to_string(), Value::String(clean_title));
            }
            if let Some(trimmed_url) = url_field
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                obj.insert("url".to_string(), Value::String(trimmed_url.to_string()));
            }
            if save {
                obj.insert("save".to_string(), Value::Bool(true));
            }
            json_items.push(Value::Object(obj));
        }
        let body = serde_json::to_vec(&json!({ "items": json_items }))
            .map_err(|err| MobileError::parse(err.to_string()))?;
        let client = self.rpc_client.clone();
        self.run_cancellable(cancel_token, async move {
            let resp = client
                .post(endpoint)
                .header(AUTHORIZATION, auth)
                .header("X-Shelf-Idempotency-Key", idem_header)
                .header(CONTENT_TYPE, "application/json; charset=utf-8")
                .body(body)
                .send()
                .await
                .map_err(map_reqwest_error)?;
            let text = read_json_response(resp).await?;
            parse_batch_clip_response_json(&text)
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn post_trigger(
        &self,
        base_url: &str,
        token: &str,
        action: &str,
        item_id: Option<String>,
        detail: Option<String>,
        require_listener: bool,
        request_id: Option<String>,
        cancel_token: Option<Arc<RequestCancelToken>>,
    ) -> Result<TriggerResponse, MobileError> {
        let endpoint = self.endpoint_url(base_url, &["trigger"])?;
        let auth = bearer_header(token)?;
        let mut payload = Map::new();
        payload.insert("action".to_string(), Value::String(action.to_string()));
        if let Some(id) = item_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            payload.insert("item_id".to_string(), Value::String(id.to_string()));
        }
        if let Some(d) = detail.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            payload.insert("detail".to_string(), Value::String(d.to_string()));
        }
        if require_listener {
            payload.insert("require_listener".to_string(), Value::Bool(true));
        }
        let idem_header = match request_id {
            Some(ref raw) => {
                validate_trigger_request_id(raw)?;
                payload.insert("request_id".to_string(), Value::String(raw.clone()));
                Some(header_value(raw, "request_id")?)
            }
            None => None,
        };
        let body = serde_json::to_vec(&Value::Object(payload))
            .map_err(|err| MobileError::parse(err.to_string()))?;
        let client = self.rpc_client.clone();
        self.run_cancellable(cancel_token, async move {
            let mut req = client
                .post(endpoint)
                .header(AUTHORIZATION, auth)
                .header(CONTENT_TYPE, "application/json; charset=utf-8");
            if let Some(hdr) = idem_header {
                req = req.header("Idempotency-Key", hdr);
            }
            let resp = req.body(body).send().await.map_err(map_reqwest_error)?;
            let text = read_json_response(resp).await?;
            parse_trigger_response_json(&text)
        })
    }

    pub fn post_handoff(
        &self,
        base_url: &str,
        token: &str,
        item_id: &str,
        to_device: &str,
        ttl_secs: i32,
        cancel_token: Option<Arc<RequestCancelToken>>,
    ) -> Result<HandoffOffer, MobileError> {
        let endpoint = self.endpoint_url(base_url, &["handoff"])?;
        let auth = bearer_header(token)?;
        let body = serde_json::to_vec(&json!({
            "item_id": item_id,
            "to_device": to_device,
            "ttl_secs": ttl_secs,
        }))
        .map_err(|err| MobileError::parse(err.to_string()))?;
        let client = self.rpc_client.clone();
        self.run_cancellable(cancel_token, async move {
            let resp = client
                .post(endpoint)
                .header(AUTHORIZATION, auth)
                .header(CONTENT_TYPE, "application/json; charset=utf-8")
                .body(body)
                .send()
                .await
                .map_err(map_reqwest_error)?;
            let text = read_json_response(resp).await?;
            parse_handoff_offer_json(&text)
        })
    }

    pub fn open_events_stream(
        &self,
        base_url: &str,
        token: &str,
        last_event_id: Option<i64>,
        callback: Arc<dyn SseEventCallback>,
    ) -> Result<Arc<SseStreamHandle>, MobileError> {
        self.open_events_stream_with_timeout(
            base_url,
            token,
            last_event_id,
            callback,
            SSE_INACTIVITY_TIMEOUT,
        )
    }
}

impl ShelfInboxClient {
    fn run_cancellable<T, F>(
        &self,
        cancel: Option<Arc<RequestCancelToken>>,
        fut: F,
    ) -> Result<T, MobileError>
    where
        F: std::future::Future<Output = Result<T, MobileError>>,
    {
        match cancel {
            Some(tok) => {
                if tok.is_cancelled() {
                    return Err(MobileError::Cancelled);
                }
                self.runtime.block_on(async move {
                    tokio::select! {
                        biased;
                        _ = wait_cancelled(&tok.cancelled, &tok.notify) => Err(MobileError::Cancelled),
                        res = fut => res,
                    }
                })
            }
            None => self.runtime.block_on(fut),
        }
    }

    fn open_events_stream_with_timeout(
        &self,
        base_url: &str,
        token: &str,
        last_event_id: Option<i64>,
        callback: Arc<dyn SseEventCallback>,
        inactivity_timeout: Duration,
    ) -> Result<Arc<SseStreamHandle>, MobileError> {
        let url = self.endpoint_url(base_url, &["events"])?;
        let auth = bearer_header(token)?;
        let last_event_header = match last_event_id {
            Some(seq) if seq > 0 => Some(header_value(&seq.to_string(), "Last-Event-ID")?),
            _ => None,
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        let notify = Arc::new(Notify::new());
        let handle = Arc::new(SseStreamHandle {
            cancelled: Arc::clone(&cancelled),
            notify: Arc::clone(&notify),
        });

        let (tx, mut rx) = mpsc::channel::<SseCallbackMsg>(SSE_CALLBACK_QUEUE_CAPACITY);
        let cancelled_cb = Arc::clone(&cancelled);
        // Dispatch all foreign callbacks on a dedicated non-Tokio OS thread so callers can safely
        // perform synchronous RPCs or drop the last Arc<ShelfInboxClient> inside callbacks.
        // The SSE stream task owns the bounded mpsc::Sender; returning on cancel/exit closes the
        // channel and terminates this thread without needing a self-deadlocking join on handle drop.
        #[allow(clippy::disallowed_methods)]
        let _cb_thread = std::thread::Builder::new()
            .name("shelf-sse-cb".to_string())
            .spawn(move || {
                while let Some(msg) = rx.blocking_recv() {
                    if cancelled_cb.load(Ordering::SeqCst) {
                        break;
                    }
                    match msg {
                        SseCallbackMsg::Open => callback.on_open(),
                        SseCallbackMsg::Event(ev) => callback.on_event(ev),
                        SseCallbackMsg::Revoked => {
                            callback.on_revoked();
                            break;
                        }
                        SseCallbackMsg::Forbidden => {
                            callback.on_forbidden();
                            break;
                        }
                        SseCallbackMsg::Failure(err) => {
                            callback.on_failure(err);
                            break;
                        }
                    }
                }
            })
            .map_err(|err| {
                MobileError::network(
                    NetworkErrorKind::Other,
                    format!("Failed to spawn SSE callback thread: {err}"),
                )
            })?;

        let client = self.sse_client.clone();
        self.runtime.spawn(async move {
            run_sse_stream_with_timeout(
                client,
                url,
                auth,
                last_event_header,
                cancelled,
                notify,
                tx,
                inactivity_timeout,
            )
            .await;
        });

        Ok(handle)
    }

    fn endpoint_url(&self, base_url: &str, segments: &[&str]) -> Result<Url, MobileError> {
        let mut url = validated_base_url(base_url, self.allow_loopback_http)?;
        {
            let mut path_segments = url.path_segments_mut().map_err(|()| {
                MobileError::invalid_input("Shelf base URL cannot accept path segments")
            })?;
            path_segments.pop_if_empty();
            for segment in segments {
                path_segments.push(segment);
            }
        }
        Ok(url)
    }
}

fn validated_base_url(raw: &str, allow_loopback_http: bool) -> Result<Url, MobileError> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(MobileError::invalid_input(
            "Shelf base URL must not be empty",
        ));
    }
    if has_control_chars(trimmed) {
        return Err(MobileError::invalid_input(
            "Shelf base URL must not contain control characters",
        ));
    }
    let url = Url::parse(trimmed)
        .map_err(|_| MobileError::invalid_input("Invalid Shelf base URL format"))?;
    let host = url
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| MobileError::invalid_input("Shelf base URL must include a host"))?;
    if has_embedded_credentials(trimmed, &url) {
        return Err(MobileError::invalid_input(
            "Shelf base URL must not include embedded credentials",
        ));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(MobileError::invalid_input(
            "Shelf base URL must not include a query string or fragment",
        ));
    }
    let scheme = url.scheme().to_ascii_lowercase();
    let allowed =
        scheme == "https" || (scheme == "http" && allow_loopback_http && is_loopback_host(host));
    if !allowed {
        return Err(MobileError::insecure_endpoint(format!(
            "Refusing non-HTTPS Shelf endpoint: {scheme}://{host}"
        )));
    }
    Ok(url)
}

fn bearer_header(token: &str) -> Result<HeaderValue, MobileError> {
    let trimmed = token.trim();
    if trimmed.is_empty() || has_control_chars(trimmed) {
        return Err(MobileError::invalid_input("Invalid bearer token"));
    }
    let mut value = HeaderValue::from_str(&format!("Bearer {trimmed}"))
        .map_err(|_| MobileError::invalid_input("Invalid bearer token header"))?;
    value.set_sensitive(true);
    Ok(value)
}

fn validate_trigger_request_id(raw: &str) -> Result<(), MobileError> {
    if raw.is_empty() {
        return Err(MobileError::invalid_input("request_id must not be empty"));
    }
    if raw.len() > 128 {
        return Err(MobileError::invalid_input(
            "request_id must be at most 128 bytes",
        ));
    }
    if !raw
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
    {
        return Err(MobileError::invalid_input(
            "request_id must contain only ASCII letters, digits, '-', '_', '.', or ':'",
        ));
    }
    Ok(())
}

fn sanitize_filename(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|&ch| {
            (ch as u32) >= 0x20 && (ch as u32) != 0x7F && ch != '"' && ch != '/' && ch != '\\'
        })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "clip.bin".to_string()
    } else {
        trimmed.to_string()
    }
}

fn header_value(raw: &str, name: &str) -> Result<HeaderValue, MobileError> {
    HeaderValue::from_str(raw)
        .map_err(|_| MobileError::invalid_input(format!("Invalid header value for {name}")))
}

fn build_tls_config(extra_roots_pem: &[u8]) -> Result<rustls::ClientConfig, MobileError> {
    ensure_crypto_provider();
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    if !extra_roots_pem.is_empty() {
        for cert_result in CertificateDer::pem_slice_iter(extra_roots_pem) {
            let cert = cert_result
                .map_err(|err| MobileError::invalid_input(format!("Invalid CA PEM: {err}")))?;
            roots
                .add(cert)
                .map_err(|err| MobileError::invalid_input(format!("Invalid CA cert: {err}")))?;
        }
    }
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut tls_config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|err| MobileError::network(NetworkErrorKind::Tls, err.to_string()))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    tls_config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(tls_config)
}

async fn read_json_response(resp: Response) -> Result<String, MobileError> {
    let resp = ensure_success(resp).await?;
    let bytes = read_bounded_bytes(resp, MAX_JSON_BYTES).await?;
    String::from_utf8(bytes)
        .map_err(|err| MobileError::parse(format!("Response was not valid UTF-8: {err}")))
}

async fn ensure_success(resp: Response) -> Result<Response, MobileError> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    let code_num = status.as_u16();
    let raw = match read_bounded_bytes(resp, MAX_ERROR_BYTES).await {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(_) => String::new(),
    };
    let (err_code, err_detail) = parse_error_body(&raw);
    let detail = err_detail
        .or_else(|| err_code.clone())
        .unwrap_or_else(|| format!("HTTP {code_num}"));
    Err(MobileError::from_http_status(code_num, err_code, detail))
}

fn parse_error_body(raw: &str) -> (Option<String>, Option<String>) {
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(raw) else {
        return (None, None);
    };
    let code = obj.get("error").and_then(Value::as_str).map(str::to_string);
    let detail = obj
        .get("message")
        .and_then(Value::as_str)
        .map(str::to_string);
    (code, detail)
}

async fn read_bounded_bytes(resp: Response, max_bytes: u64) -> Result<Vec<u8>, MobileError> {
    if let Some(declared) = resp.content_length()
        && declared > max_bytes
    {
        return Err(MobileError::response_too_large(format!(
            "Response declared {declared} bytes (limit {max_bytes})"
        )));
    }
    let mut stream = resp.bytes_stream();
    let mut out = Vec::new();
    while let Some(chunk_result) = stream.next().await {
        let chunk = chunk_result.map_err(map_reqwest_error)?;
        let next_len = out.len().saturating_add(chunk.len());
        if u64::try_from(next_len).unwrap_or(u64::MAX) > max_bytes {
            return Err(MobileError::response_too_large(format!(
                "Response exceeded {max_bytes} bytes"
            )));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

fn map_reqwest_error(err: reqwest::Error) -> MobileError {
    let mut chain = err.to_string().to_ascii_lowercase();
    let mut source = std::error::Error::source(&err);
    while let Some(s) = source {
        chain.push(' ');
        chain.push_str(&s.to_string().to_ascii_lowercase());
        source = s.source();
    }
    let kind = if err.is_timeout() || chain.contains("timed out") {
        NetworkErrorKind::Timeout
    } else if chain.contains("failed to lookup address")
        || chain.contains("dns")
        || chain.contains("name or service not known")
        || chain.contains("nodename nor servname")
    {
        NetworkErrorKind::Dns
    } else if chain.contains("invalid peer certificate")
        || chain.contains("unknown issuer")
        || chain.contains("webpki")
        || chain.contains("certificate")
        || chain.contains("tls")
        || chain.contains("ssl")
        || chain.contains("handshake")
    {
        NetworkErrorKind::Tls
    } else if err.is_connect() {
        NetworkErrorKind::Connect
    } else {
        NetworkErrorKind::Other
    };
    MobileError::network(kind, err.to_string())
}

#[allow(clippy::too_many_arguments)]
async fn run_sse_stream_with_timeout(
    client: Client,
    url: Url,
    auth: HeaderValue,
    last_event_id: Option<HeaderValue>,
    cancelled: Arc<AtomicBool>,
    notify: Arc<Notify>,
    tx: mpsc::Sender<SseCallbackMsg>,
    inactivity_timeout: Duration,
) {
    let terminal_sent = AtomicBool::new(false);

    let mut req = client
        .get(url)
        .header(AUTHORIZATION, auth)
        .header(ACCEPT, "text/event-stream");
    if let Some(last_id) = last_event_id {
        req = req.header("Last-Event-ID", last_id);
    }

    let deadline = tokio::time::sleep(inactivity_timeout);
    tokio::pin!(deadline);

    let resp = tokio::select! {
        _ = wait_cancelled(&cancelled, &notify) => return,
        () = &mut deadline => {
            send_terminal(
                &tx,
                SseCallbackMsg::Failure(MobileError::network(
                    NetworkErrorKind::Timeout,
                    "SSE stream timed out waiting for response headers",
                )),
                &cancelled,
                &notify,
                &terminal_sent,
            )
            .await;
            return;
        }
        res = req.send() => match res {
            Ok(resp) => resp,
            Err(err) => {
                send_terminal(
                    &tx,
                    SseCallbackMsg::Failure(map_reqwest_error(err)),
                    &cancelled,
                    &notify,
                    &terminal_sent,
                )
                .await;
                return;
            }
        }
    };

    let status = resp.status();
    if status.as_u16() == 401 {
        send_terminal(
            &tx,
            SseCallbackMsg::Revoked,
            &cancelled,
            &notify,
            &terminal_sent,
        )
        .await;
        return;
    }
    if status.as_u16() == 403 {
        send_terminal(
            &tx,
            SseCallbackMsg::Forbidden,
            &cancelled,
            &notify,
            &terminal_sent,
        )
        .await;
        return;
    }
    if !status.is_success() {
        let err = tokio::select! {
            _ = wait_cancelled(&cancelled, &notify) => return,
            () = tokio::time::sleep(inactivity_timeout) => {
                MobileError::network(
                    NetworkErrorKind::Timeout,
                    "SSE stream timed out reading error response body",
                )
            }
            res = ensure_success(resp) => res.err().unwrap_or_else(|| {
                MobileError::from_http_status(
                    status.as_u16(),
                    None,
                    format!("SSE HTTP {}", status.as_u16()),
                )
            }),
        };
        send_terminal(
            &tx,
            SseCallbackMsg::Failure(err),
            &cancelled,
            &notify,
            &terminal_sent,
        )
        .await;
        return;
    }

    if !send_cb(&tx, SseCallbackMsg::Open, &cancelled, &notify).await {
        return;
    }

    let mut parser = SseParser::new(MAX_SSE_EVENT_BYTES);
    let mut stream = resp.bytes_stream();
    deadline
        .as_mut()
        .reset(tokio::time::Instant::now() + inactivity_timeout);

    loop {
        tokio::select! {
            _ = wait_cancelled(&cancelled, &notify) => {
                return;
            }
            () = &mut deadline => {
                send_terminal(
                    &tx,
                    SseCallbackMsg::Failure(MobileError::network(
                        NetworkErrorKind::Timeout,
                        "SSE stream stalled with no incoming data",
                    )),
                    &cancelled,
                    &notify,
                    &terminal_sent,
                )
                .await;
                return;
            }
            maybe_chunk = stream.next() => {
                match maybe_chunk {
                    Some(Ok(chunk)) => {
                        if !chunk.is_empty() {
                            // Reset watchdog on EVERY byte chunk including `: keepalive` comments.
                            deadline.as_mut().reset(tokio::time::Instant::now() + inactivity_timeout);
                        }
                        let raw_events = match parser.feed(&chunk) {
                            Ok(events) => events,
                            Err(err) => {
                                send_terminal(
                                    &tx,
                                    SseCallbackMsg::Failure(err),
                                    &cancelled,
                                    &notify,
                                    &terminal_sent,
                                )
                                .await;
                                return;
                            }
                        };
                        for raw_event in raw_events {
                            if cancelled.load(Ordering::SeqCst) {
                                return;
                            }
                            if let Ok(Some(parsed)) = parse_sse_event_json(
                                raw_event.event_type,
                                raw_event.id,
                                &raw_event.data,
                            ) && !send_cb(&tx, SseCallbackMsg::Event(parsed), &cancelled, &notify).await
                            {
                                return;
                            }
                        }
                    }
                    Some(Err(err)) => {
                        send_terminal(
                            &tx,
                            SseCallbackMsg::Failure(map_reqwest_error(err)),
                            &cancelled,
                            &notify,
                            &terminal_sent,
                        )
                        .await;
                        return;
                    }
                    None => {
                        send_terminal(
                            &tx,
                            SseCallbackMsg::Failure(MobileError::network(
                                NetworkErrorKind::Other,
                                "SSE stream closed by server",
                            )),
                            &cancelled,
                            &notify,
                            &terminal_sent,
                        )
                        .await;
                        return;
                    }
                }
            }
        }
    }
}

async fn send_cb(
    tx: &mpsc::Sender<SseCallbackMsg>,
    msg: SseCallbackMsg,
    cancelled: &AtomicBool,
    notify: &Notify,
) -> bool {
    tokio::select! {
        biased;
        _ = wait_cancelled(cancelled, notify) => false,
        res = tx.send(msg) => res.is_ok(),
    }
}

async fn send_terminal(
    tx: &mpsc::Sender<SseCallbackMsg>,
    msg: SseCallbackMsg,
    cancelled: &AtomicBool,
    notify: &Notify,
    terminal_sent: &AtomicBool,
) {
    if !cancelled.load(Ordering::SeqCst) && !terminal_sent.swap(true, Ordering::SeqCst) {
        let _ = send_cb(tx, msg, cancelled, notify).await;
    }
}

async fn wait_cancelled(cancelled: &AtomicBool, notify: &Notify) {
    loop {
        let notified = notify.notified();
        if cancelled.load(Ordering::SeqCst) {
            return;
        }
        notified.await;
    }
}

#[derive(Debug, PartialEq, Eq)]
struct RawSseEvent {
    event_type: Option<String>,
    id: Option<String>,
    data: String,
}

/// Incremental WHATWG-compliant SSE parser supporting `\r\n`, `\n`, `\r`, BOM stripping,
/// comments, multi-line `data:`, and strict per-event/line byte caps.
#[derive(Debug)]
struct SseParser {
    max_event_bytes: usize,
    bom_checked: bool,
    pending_cr: bool,
    line_buf: Vec<u8>,
    event_type: Option<String>,
    last_event_id: Option<String>,
    data_buf: String,
    has_data: bool,
}

impl SseParser {
    fn new(max_event_bytes: usize) -> Self {
        Self {
            max_event_bytes,
            bom_checked: false,
            pending_cr: false,
            line_buf: Vec::new(),
            event_type: None,
            last_event_id: None,
            data_buf: String::new(),
            has_data: false,
        }
    }

    fn feed(&mut self, mut chunk: &[u8]) -> Result<Vec<RawSseEvent>, MobileError> {
        let mut events = Vec::new();
        let mut i = 0;

        if !self.bom_checked && !chunk.is_empty() {
            if chunk.starts_with(&[0xEF, 0xBB, 0xBF]) {
                chunk = &chunk[3..];
                self.bom_checked = true;
            } else if self.line_buf.is_empty()
                && chunk.len() < 3
                && [0xEF, 0xBB, 0xBF].starts_with(chunk)
            {
                // Wait for remaining BOM bytes.
                self.line_buf.extend_from_slice(chunk);
                return Ok(events);
            } else if !self.line_buf.is_empty() && self.line_buf.len() < 3 {
                let mut combined = std::mem::take(&mut self.line_buf);
                combined.extend_from_slice(chunk);
                self.bom_checked = true;
                if combined.starts_with(&[0xEF, 0xBB, 0xBF]) {
                    return self.feed(&combined[3..]);
                }
                return self.feed(&combined);
            } else {
                self.bom_checked = true;
            }
        }

        while i < chunk.len() {
            let b = chunk[i];
            if self.pending_cr {
                self.pending_cr = false;
                if b == b'\n' {
                    i += 1;
                    continue;
                }
            }
            match b {
                b'\r' => {
                    self.pending_cr = true;
                    if let Some(ev) = self.finish_line()? {
                        events.push(ev);
                    }
                }
                b'\n' => {
                    if let Some(ev) = self.finish_line()? {
                        events.push(ev);
                    }
                }
                _ => {
                    if self.line_buf.len() >= self.max_event_bytes {
                        return Err(MobileError::response_too_large(format!(
                            "SSE line exceeded {} bytes",
                            self.max_event_bytes
                        )));
                    }
                    self.line_buf.push(b);
                }
            }
            i += 1;
        }
        Ok(events)
    }

    fn finish_line(&mut self) -> Result<Option<RawSseEvent>, MobileError> {
        let raw_line = std::mem::take(&mut self.line_buf);
        if raw_line.is_empty() {
            if !self.has_data {
                self.event_type = None;
                return Ok(None);
            }
            let event_type = self.event_type.take();
            let id = if event_type.as_deref() == Some("reset") {
                None
            } else {
                self.last_event_id.clone()
            };
            let event = RawSseEvent {
                event_type,
                id,
                data: std::mem::take(&mut self.data_buf),
            };
            self.has_data = false;
            return Ok(Some(event));
        }

        if raw_line[0] == b':' {
            return Ok(None);
        }

        let line = String::from_utf8_lossy(&raw_line);
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line.as_ref(), ""),
        };

        match field {
            "event" => {
                self.event_type = Some(value.to_string());
            }
            "data" => {
                let extra = value.len() + usize::from(self.has_data);
                if self.data_buf.len().saturating_add(extra) > self.max_event_bytes {
                    return Err(MobileError::response_too_large(format!(
                        "SSE event exceeded {} bytes",
                        self.max_event_bytes
                    )));
                }
                if self.has_data {
                    self.data_buf.push('\n');
                }
                self.data_buf.push_str(value);
                self.has_data = true;
            }
            "id" if !value.contains('\0') => {
                if value.is_empty() {
                    self.last_event_id = None;
                } else {
                    self.last_event_id = Some(value.to_string());
                }
            }
            _ => {}
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, mpsc};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    #[derive(Debug, Default)]
    struct RecordedCallbacks {
        opened: bool,
        events: Vec<SseEvent>,
        revoked: bool,
        forbidden: bool,
        failures: Vec<MobileError>,
    }

    #[derive(Debug)]
    struct TestSseCallback {
        state: Mutex<RecordedCallbacks>,
        done: Notify,
    }

    impl TestSseCallback {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new(RecordedCallbacks::default()),
                done: Notify::new(),
            })
        }

        fn snapshot(&self) -> RecordedCallbacks {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            RecordedCallbacks {
                opened: guard.opened,
                events: guard.events.clone(),
                revoked: guard.revoked,
                forbidden: guard.forbidden,
                failures: guard.failures.clone(),
            }
        }
    }

    impl SseEventCallback for TestSseCallback {
        fn on_open(&self) {
            self.state.lock().unwrap_or_else(|p| p.into_inner()).opened = true;
            self.done.notify_waiters();
        }

        fn on_event(&self, event: SseEvent) {
            self.state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .events
                .push(event);
            self.done.notify_waiters();
        }

        fn on_revoked(&self) {
            self.state.lock().unwrap_or_else(|p| p.into_inner()).revoked = true;
            self.done.notify_waiters();
        }

        fn on_forbidden(&self) {
            self.state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .forbidden = true;
            self.done.notify_waiters();
        }

        fn on_failure(&self, error: MobileError) {
            self.state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .failures
                .push(error);
            self.done.notify_waiters();
        }
    }

    async fn read_http_request(socket: &mut tokio::net::TcpStream) -> Vec<u8> {
        let mut buf = Vec::new();
        let mut temp = [0u8; 4096];
        let mut expected_total: Option<usize> = None;
        loop {
            let n = socket.read(&mut temp).await.expect("read request bytes");
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&temp[..n]);
            if expected_total.is_none()
                && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
            {
                let header_end = pos + 4;
                let headers = String::from_utf8_lossy(&buf[..pos]);
                let content_len = headers
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                expected_total = Some(header_end + content_len);
            }
            if let Some(total) = expected_total
                && buf.len() >= total
            {
                break;
            }
        }
        buf
    }

    fn spawn_single_response(
        status: &'static str,
        content_type: &'static str,
        body: String,
    ) -> (String, tokio::task::JoinHandle<String>) {
        spawn_single_response_with_extra_headers(status, content_type, "", body)
    }

    fn spawn_single_response_with_extra_headers(
        status: &'static str,
        content_type: &'static str,
        extra_headers: &'static str,
        body: String,
    ) -> (String, tokio::task::JoinHandle<String>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = listener.local_addr().expect("local addr");
        let body_bytes = body.into_bytes();
        let handle = tokio::spawn(async move {
            let listener = TcpListener::from_std(listener).expect("tokio listener");
            let (mut socket, _) = listener.accept().await.expect("accept");
            let req = read_http_request(&mut socket).await;
            let resp_head = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n{extra_headers}Connection: close\r\n\r\n",
                body_bytes.len()
            );
            socket
                .write_all(resp_head.as_bytes())
                .await
                .expect("write head");
            socket.write_all(&body_bytes).await.expect("write body");
            drop(socket.shutdown().await);
            String::from_utf8_lossy(&req).into_owned()
        });
        (format!("http://{addr}"), handle)
    }

    fn test_runtime() -> Runtime {
        RuntimeBuilder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(2)
            .enable_all()
            .build()
            .expect("test runtime")
    }

    async fn wait_for(cb: &TestSseCallback, mut pred: impl FnMut(&RecordedCallbacks) -> bool) {
        let result = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let notified = cb.done.notified();
                if pred(&cb.snapshot()) {
                    return;
                }
                notified.await;
            }
        })
        .await;
        assert!(
            result.is_ok(),
            "timed out waiting for SSE callback condition"
        );
    }

    #[test]
    fn sse_parser_handles_bom_crlf_cr_comments_and_multiline_data() {
        let mut parser = SseParser::new(1024);
        let part1 = b"\xEF\xBB\xBF: keepalive\r\nevent: stored\rid: 7\rdata: {\"kind\":\"stored\",";
        let part2 = b"\n\ndata: second\r\n\r\n";
        assert!(parser.feed(part1).expect("part1").is_empty());
        let events = parser.feed(part2).expect("part2");
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].event_type.as_deref(), Some("stored"));
        assert_eq!(events[0].id.as_deref(), Some("7"));
        assert_eq!(events[0].data, "{\"kind\":\"stored\",");
        assert_eq!(events[1].event_type, None);
        assert_eq!(events[1].id.as_deref(), Some("7"));
        assert_eq!(events[1].data, "second");
    }

    #[test]
    fn sse_parser_rejects_oversized_event_and_line() {
        let mut parser = SseParser::new(16);
        let err = parser
            .feed(b"data: 12345678901234567\n\n")
            .expect_err("oversized line");
        assert!(matches!(err, MobileError::ResponseTooLarge { .. }));

        let mut parser2 = SseParser::new(16);
        let err2 = parser2
            .feed(b"data: 123456789\ndata: 123456789\n\n")
            .expect_err("oversized event");
        assert!(matches!(err2, MobileError::ResponseTooLarge { .. }));
    }

    #[test]
    fn client_refuses_redirects_maps_statuses_and_caps_response_size() {
        let client = ShelfInboxClient::new(true).expect("client");

        // 302 redirect must never be followed.
        let rt = test_runtime();
        let (url_302, req_302) = rt.block_on(async {
            spawn_single_response_with_extra_headers(
                "302 Found",
                "text/plain",
                "Location: https://evil.example/\r\n",
                String::new(),
            )
        });
        let err = client
            .get_me(&url_302, "shf_tok123", None)
            .expect_err("302 must fail");
        assert!(matches!(err, MobileError::HttpError { status: 302, .. }));
        let raw_req = rt.block_on(req_302).expect("join");
        assert!(
            raw_req.contains("Authorization: Bearer shf_tok123")
                || raw_req.contains("authorization: Bearer shf_tok123")
        );

        // Status mappings: 401, 403, 404, 429, 500 + token redaction in error detail.
        for (status, body, check) in [
            (
                "401 Unauthorized",
                r#"{"error":"revoked","message":"bad shf_secret123"}"#,
                "401",
            ),
            (
                "403 Forbidden",
                r#"{"error":"forbidden","message":"nope"}"#,
                "403",
            ),
            ("404 Not Found", r#"{"error":"missing"}"#, "404"),
            ("429 Too Many Requests", r#"{"error":"slow_down"}"#, "429"),
            ("500 Internal Server Error", r#"{"error":"boom"}"#, "500"),
        ] {
            let (url, _h) = rt.block_on(async {
                spawn_single_response(status, "application/json", body.to_string())
            });
            let err = client.get_me(&url, "shf_tok", None).expect_err(check);
            match check {
                "401" => {
                    assert!(matches!(err, MobileError::Unauthorized { .. }));
                    assert!(!err.to_string().contains("secret123"));
                }
                "403" => assert!(matches!(err, MobileError::Forbidden { .. })),
                "404" => assert!(matches!(err, MobileError::NotFound { .. })),
                "429" => assert!(matches!(err, MobileError::RateLimited { .. })),
                "500" => assert!(matches!(err, MobileError::ServerError { status: 500, .. })),
                _ => unreachable!(),
            }
        }

        // Oversize declared Content-Length must be rejected before buffering.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.set_nonblocking(true).expect("nb");
        let addr = listener.local_addr().expect("addr");
        let _big = rt.spawn(async move {
            let listener = TcpListener::from_std(listener).expect("tokio");
            if let Ok((mut socket, _)) = listener.accept().await {
                let _ = read_http_request(&mut socket).await;
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    MAX_JSON_BYTES + 1
                );
                drop(socket.write_all(head.as_bytes()).await);
            }
        });
        let err = client
            .get_me(&format!("http://{addr}"), "shf_tok", None)
            .expect_err("oversized must fail");
        assert!(matches!(err, MobileError::ResponseTooLarge { .. }));
    }

    #[test]
    fn client_uploads_multipart_media_and_batch_clips_and_percent_encodes_item_id() {
        let client = ShelfInboxClient::new(true).expect("client");
        let rt = test_runtime();
        let post_fixture = std::fs::read_to_string(format!(
            "{}/../../contracts/inbox-v2/post_clip.json",
            env!("CARGO_MANIFEST_DIR")
        ))
        .expect("post_clip.json");

        let (img_url, img_req) = rt.block_on(async {
            spawn_single_response("200 OK", "application/json", post_fixture.clone())
        });
        let posted = client
            .post_image_clip(
                &img_url,
                "shf_tok",
                vec![0x89, b'P', b'N', b'G'],
                "image/png",
                "shot.png",
                Some("Shot\nTitle".to_string()),
                Some("https://example.com".to_string()),
                "idem-1",
                None,
            )
            .expect("post image clip");
        assert_eq!(posted.id, "019b5786-a300-70ac-bfdc-9dbf084c5b70");
        let raw_img = rt.block_on(img_req).expect("img req");
        assert!(raw_img.contains("name=\"media\""));
        assert!(raw_img.contains("filename=\"shot.png\""));
        assert!(raw_img.contains("ShotTitle"));

        let batch_fixture = std::fs::read_to_string(format!(
            "{}/../../contracts/inbox-v2/post_batch_handful.json",
            env!("CARGO_MANIFEST_DIR")
        ))
        .expect("post_batch_handful.json");
        let (batch_url, batch_req) = rt
            .block_on(async { spawn_single_response("200 OK", "application/json", batch_fixture) });
        let ids = client
            .post_batch_clips(
                &batch_url,
                "shf_tok",
                vec![
                    BatchClipEntry::Text {
                        text: "hello".to_string(),
                        title: None,
                        url: None,
                        save: true,
                    },
                    BatchClipEntry::Image {
                        bytes: vec![1, 2, 3],
                        mime: "image/png".to_string(),
                        title: Some("img".to_string()),
                        url: None,
                        save: false,
                    },
                ],
                "idem-batch",
                None,
            )
            .expect("post batch");
        assert_eq!(ids.len(), 2);
        let raw_batch = rt.block_on(batch_req).expect("batch req");
        assert!(raw_batch.contains("\"base64\":\"AQID\""));
        assert!(raw_batch.contains("\"save\":true"));

        // Path segment percent-encoding prevents `../me` traversal.
        let item_fixture = std::fs::read_to_string(format!(
            "{}/../../contracts/inbox-v2/item_text.json",
            env!("CARGO_MANIFEST_DIR")
        ))
        .expect("item_text.json");
        let (item_url, item_req) = rt
            .block_on(async { spawn_single_response("200 OK", "application/json", item_fixture) });
        let _ = client
            .get_item(&item_url, "shf_tok", "../me?x=1", None)
            .expect("get item");
        let raw_item = rt.block_on(item_req).expect("item req");
        let request_line = raw_item.lines().next().unwrap_or("");
        assert!(
            request_line.starts_with("GET /item/..%2Fme%3Fx=1 ")
                || request_line.starts_with("GET /item/..%2Fme%3Fx%3D1 "),
            "unexpected request line: {request_line}"
        );
    }

    #[test]
    fn client_streams_sse_sends_last_event_id_handles_revoked_forbidden_and_cancel() {
        let client = ShelfInboxClient::new(true).expect("client");
        let rt = test_runtime();

        // 1. Live stream with keepalive comment, event, and clean cancel() suppressing on_failure.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind sse");
        listener.set_nonblocking(true).expect("nb");
        let addr = listener.local_addr().expect("addr");
        let sse_req_handle = rt.spawn(async move {
            let listener = TcpListener::from_std(listener).expect("tokio");
            let (mut socket, _) = listener.accept().await.expect("accept");
            let req = read_http_request(&mut socket).await;
            let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\n\r\n: keepalive\n\nevent: stored\nid: 12\ndata: {\"kind\":\"stored\",\"seq\":12,\ndata: \"item_id\":\"abc\"}\n\n";
            drop(socket.write_all(head.as_bytes()).await);
            tokio::time::sleep(Duration::from_secs(5)).await;
            String::from_utf8_lossy(&req).into_owned()
        });

        let cb = TestSseCallback::new();
        let stream = client
            .open_events_stream(&format!("http://{addr}"), "shf_tok", Some(11), cb.clone())
            .expect("open stream");

        rt.block_on(wait_for(&cb, |s| !s.events.is_empty()));
        stream.cancel();
        rt.block_on(async {
            tokio::time::sleep(Duration::from_millis(50)).await;
        });

        let snap = cb.snapshot();
        assert!(snap.opened);
        assert_eq!(snap.events.len(), 1);
        assert_eq!(snap.events[0].event_type, "stored");
        assert_eq!(snap.events[0].seq, Some(12));
        assert!(snap.failures.is_empty(), "cancel must suppress on_failure");
        sse_req_handle.abort();

        // Verify Last-Event-ID via 401 and 403 handlers too.
        let (url_401, req_401) = rt.block_on(async {
            spawn_single_response("401 Unauthorized", "application/json", "{}".to_string())
        });
        let cb_401 = TestSseCallback::new();
        let _h401 = client
            .open_events_stream(&url_401, "shf_tok", Some(7), cb_401.clone())
            .expect("open 401");
        rt.block_on(wait_for(&cb_401, |s| s.revoked));
        assert!(cb_401.snapshot().revoked);
        assert!(cb_401.snapshot().failures.is_empty());
        let raw_401 = rt.block_on(req_401).expect("join 401").to_ascii_lowercase();
        assert!(raw_401.contains("last-event-id: 7"));

        let (url_403, _req_403) = rt.block_on(async {
            spawn_single_response("403 Forbidden", "application/json", "{}".to_string())
        });
        let cb_403 = TestSseCallback::new();
        let _h403 = client
            .open_events_stream(&url_403, "shf_tok", None, cb_403.clone())
            .expect("open 403");
        rt.block_on(wait_for(&cb_403, |s| s.forbidden));
        assert!(cb_403.snapshot().forbidden);
        assert!(cb_403.snapshot().failures.is_empty());
    }

    #[test]
    fn client_verifies_tls_with_extra_roots_pem_and_rejects_untrusted_cert() {
        let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
            .expect("generate self-signed cert");
        let cert_der = certified.cert.der().clone();
        let cert_pem = format!(
            "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
            BASE64_STANDARD.encode(cert_der.as_ref())
        )
        .into_bytes();
        let key_der =
            rustls_pki_types::PrivatePkcs8KeyDer::from(certified.signing_key.serialize_der());

        ensure_crypto_provider();
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let server_cfg = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("protocol versions")
            .with_no_client_auth()
            .with_single_cert(
                vec![cert_der],
                rustls_pki_types::PrivateKeyDer::Pkcs8(key_der),
            )
            .expect("server tls config");
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_cfg));

        let me_fixture = std::fs::read_to_string(format!(
            "{}/../../contracts/inbox-v2/me.json",
            env!("CARGO_MANIFEST_DIR")
        ))
        .expect("me.json");

        let rt = test_runtime();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind tls");
        listener.set_nonblocking(true).expect("nb");
        let port = listener.local_addr().expect("addr").port();
        let server_handle = rt.spawn(async move {
            let listener = TcpListener::from_std(listener).expect("tokio");
            for _ in 0..2 {
                let Ok((tcp, _)) = listener.accept().await else {
                    break;
                };
                if let Ok(mut tls) = acceptor.accept(tcp).await {
                    let mut buf = [0u8; 4096];
                    drop(tls.read(&mut buf).await);
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        me_fixture.len()
                    );
                    drop(tls.write_all(head.as_bytes()).await);
                    drop(tls.write_all(me_fixture.as_bytes()).await);
                    drop(tls.shutdown().await);
                }
            }
        });

        let url = format!("https://localhost:{port}");

        // Without the custom root, TLS verification must reject the self-signed cert.
        let strict_client = ShelfInboxClient::new(false).expect("strict client");
        let err = strict_client
            .get_me(&url, "shf_tls_test", None)
            .expect_err("untrusted cert must fail");
        assert!(
            matches!(
                err,
                MobileError::Network {
                    kind: NetworkErrorKind::Tls,
                    ..
                }
            ),
            "expected TLS error, got {err:?}"
        );

        // With the custom root PEM, the HTTPS call succeeds even with allow_loopback_http=false.
        let pinned_client =
            ShelfInboxClient::new_with_extra_roots_pem(false, cert_pem).expect("pinned client");
        let me = pinned_client
            .get_me(&url, "shf_tls_test", None)
            .expect("pinned TLS call must succeed");
        assert_eq!(me.device, "Contract Phone");
        server_handle.abort();
    }

    #[test]
    fn sse_reset_does_not_inherit_stale_last_event_id_and_empty_id_clears() {
        let mut parser = SseParser::new(1024);
        let frames = b"event: stored\nid: 7\ndata: {\"kind\":\"stored\"}\n\nevent: reset\ndata: {\"current_seq\":50,\"reason\":\"lagged\"}\n\nid:\nevent: stored\ndata: {\"kind\":\"stored\"}\n\n";
        let events = parser.feed(frames).expect("parse frames");
        assert_eq!(events.len(), 3);

        let stored = parse_sse_event_json(
            events[0].event_type.clone(),
            events[0].id.clone(),
            &events[0].data,
        )
        .expect("stored ok")
        .expect("stored some");
        assert_eq!(stored.event_type, "stored");
        assert_eq!(stored.seq, Some(7));

        let reset = parse_sse_event_json(
            events[1].event_type.clone(),
            events[1].id.clone(),
            &events[1].data,
        )
        .expect("reset ok")
        .expect("reset some");
        assert_eq!(reset.event_type, "reset");
        assert_eq!(reset.seq, None);
        assert_eq!(reset.current_seq, Some(50));

        let after_empty_id = parse_sse_event_json(
            events[2].event_type.clone(),
            events[2].id.clone(),
            &events[2].data,
        )
        .expect("after empty id ok")
        .expect("after empty id some");
        assert_eq!(after_empty_id.event_type, "stored");
        assert_eq!(after_empty_id.seq, None);
    }

    #[test]
    fn post_image_clip_sanitizes_filename() {
        assert_eq!(
            sanitize_filename("../dir\\evil\"\r\nX-Inject: 1.png"),
            "..direvilX-Inject: 1.png"
        );
        assert_eq!(sanitize_filename("\r\n\"/\\ \x7f"), "clip.bin");
        assert_eq!(sanitize_filename(""), "clip.bin");

        let client = ShelfInboxClient::new(true).expect("client");
        let rt = test_runtime();
        let post_fixture = std::fs::read_to_string(format!(
            "{}/../../contracts/inbox-v2/post_clip.json",
            env!("CARGO_MANIFEST_DIR")
        ))
        .expect("post_clip.json");

        let (url, req_h) = rt
            .block_on(async { spawn_single_response("200 OK", "application/json", post_fixture) });
        let _ = client
            .post_image_clip(
                &url,
                "shf_tok",
                vec![0x89, b'P', b'N', b'G'],
                "image/png",
                "bad/name\\\"with\r\nnewline.png",
                None,
                None,
                "idem-fn",
                None,
            )
            .expect("post sanitized filename");
        let raw_req = rt.block_on(req_h).expect("raw req");
        assert!(raw_req.contains("filename=\"badnamewithnewline.png\""));
        assert!(!raw_req.contains("filename=\"bad/name"));
    }

    #[test]
    fn sse_callback_runs_outside_tokio_supports_sync_rpc_and_drop_last_client_arc() {
        let now_fixture = std::fs::read_to_string(format!(
            "{}/../../contracts/inbox-v2/now.json",
            env!("CARGO_MANIFEST_DIR")
        ))
        .expect("now.json");

        // 1. Synchronous get_now() inside on_open() succeeds without panicking.
        let rt = test_runtime();
        let (now_url, now_h) =
            rt.block_on(async { spawn_single_response("200 OK", "application/json", now_fixture) });

        let sse_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind sse");
        sse_listener.set_nonblocking(true).expect("nb");
        let sse_addr = sse_listener.local_addr().expect("addr");
        let (gate_tx, gate_rx) = tokio::sync::oneshot::channel::<()>();
        let sse_server = rt.spawn(async move {
            let listener = TcpListener::from_std(sse_listener).expect("tokio");
            let (mut socket, _) = listener.accept().await.expect("accept");
            let _ = read_http_request(&mut socket).await;
            drop(gate_rx.await);
            let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n";
            drop(socket.write_all(head.as_bytes()).await);
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        struct SyncRpcCallback {
            client: Mutex<Option<Arc<ShelfInboxClient>>>,
            now_url: String,
            result: Mutex<Option<Result<NowResponse, MobileError>>>,
            done: mpsc::Sender<()>,
        }

        impl SseEventCallback for SyncRpcCallback {
            fn on_open(&self) {
                let client = self
                    .client
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone()
                    .expect("client present");
                let res = client.get_now(&self.now_url, "shf_tok", None);
                *self.result.lock().unwrap_or_else(|p| p.into_inner()) = Some(res);
                self.done.send(()).expect("notify test done");
            }
            fn on_event(&self, _event: SseEvent) {}
            fn on_revoked(&self) {}
            fn on_forbidden(&self) {}
            fn on_failure(&self, _error: MobileError) {}
        }

        let client = Arc::new(ShelfInboxClient::new(true).expect("client"));
        let (done_tx, done_rx) = mpsc::channel();
        let cb = Arc::new(SyncRpcCallback {
            client: Mutex::new(Some(Arc::clone(&client))),
            now_url,
            result: Mutex::new(None),
            done: done_tx,
        });
        let handle = client
            .open_events_stream(&format!("http://{sse_addr}"), "shf_tok", None, cb.clone())
            .expect("open sse");
        gate_tx.send(()).expect("open gate");
        done_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("on_open sync RPC finished");
        let res = cb
            .result
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
            .expect("result populated")
            .expect("get_now succeeded inside on_open");
        assert_eq!(res.device, "Contract Phone");
        handle.cancel();
        let raw_now = rt.block_on(now_h).expect("now server");
        assert!(raw_now.contains("GET /now "));
        sse_server.abort();
        drop(cb);
        drop(client);

        // 2. Dropping the last Arc<ShelfInboxClient> inside on_open() succeeds without panicking.
        let drop_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind sse drop");
        drop_listener.set_nonblocking(true).expect("nb");
        let drop_addr = drop_listener.local_addr().expect("addr");
        let (drop_gate_tx, drop_gate_rx) = tokio::sync::oneshot::channel::<()>();
        let drop_server = rt.spawn(async move {
            let listener = TcpListener::from_std(drop_listener).expect("tokio");
            let (mut socket, _) = listener.accept().await.expect("accept");
            let _ = read_http_request(&mut socket).await;
            drop(drop_gate_rx.await);
            let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n";
            drop(socket.write_all(head.as_bytes()).await);
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        struct DropClientCallback {
            client: Mutex<Option<Arc<ShelfInboxClient>>>,
            done: mpsc::Sender<()>,
        }

        impl SseEventCallback for DropClientCallback {
            fn on_open(&self) {
                let last_arc = self.client.lock().unwrap_or_else(|p| p.into_inner()).take();
                drop(last_arc);
                self.done.send(()).expect("notify drop done");
            }
            fn on_event(&self, _event: SseEvent) {}
            fn on_revoked(&self) {}
            fn on_forbidden(&self) {}
            fn on_failure(&self, _error: MobileError) {}
        }

        let client2 = Arc::new(ShelfInboxClient::new(true).expect("client2"));
        let weak_client2 = Arc::downgrade(&client2);
        let (done2_tx, done2_rx) = mpsc::channel();
        let cb2 = Arc::new(DropClientCallback {
            client: Mutex::new(Some(client2)),
            done: done2_tx,
        });
        let _handle2 = weak_client2
            .upgrade()
            .expect("alive")
            .open_events_stream(&format!("http://{drop_addr}"), "shf_tok", None, cb2)
            .expect("open sse2");
        assert!(weak_client2.upgrade().is_some());
        drop_gate_tx.send(()).expect("open drop gate");
        done2_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("on_open drop client finished");
        assert!(
            weak_client2.upgrade().is_none(),
            "last Arc<ShelfInboxClient> must be dropped inside on_open"
        );
        drop_server.abort();
    }

    #[test]
    fn sse_cancel_from_inside_on_open_and_on_event_exits_cleanly_without_failure() {
        let rt = test_runtime();

        // Cancel inside on_open(): subsequent event & EOF must not be delivered, no on_failure().
        let listener1 = std::net::TcpListener::bind("127.0.0.1:0").expect("bind 1");
        listener1.set_nonblocking(true).expect("nb");
        let addr1 = listener1.local_addr().expect("addr");
        let (gate1_tx, gate1_rx) = tokio::sync::oneshot::channel::<()>();
        let srv1 = rt.spawn(async move {
            let listener = TcpListener::from_std(listener1).expect("tokio");
            let (mut socket, _) = listener.accept().await.expect("accept");
            let _ = read_http_request(&mut socket).await;
            drop(gate1_rx.await);
            let payload = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\nevent: stored\nid: 1\ndata: {\"kind\":\"stored\",\"seq\":1}\n\n";
            drop(socket.write_all(payload.as_bytes()).await);
            drop(socket.shutdown().await);
        });

        struct SelfCancelCallback {
            cancel_on_open: bool,
            handle: Mutex<Option<Arc<SseStreamHandle>>>,
            events: Mutex<Vec<SseEvent>>,
            failures: Mutex<Vec<MobileError>>,
            done: mpsc::Sender<()>,
        }

        impl SseEventCallback for SelfCancelCallback {
            fn on_open(&self) {
                if self.cancel_on_open {
                    if let Some(h) = self
                        .handle
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .as_ref()
                    {
                        h.cancel();
                    }
                    self.done.send(()).expect("notify cancel on_open");
                }
            }
            fn on_event(&self, event: SseEvent) {
                self.events
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(event);
                if !self.cancel_on_open {
                    if let Some(h) = self
                        .handle
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .as_ref()
                    {
                        h.cancel();
                    }
                    self.done.send(()).expect("notify cancel on_event");
                }
            }
            fn on_revoked(&self) {}
            fn on_forbidden(&self) {}
            fn on_failure(&self, error: MobileError) {
                self.failures
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(error);
            }
        }

        let client = ShelfInboxClient::new(true).expect("client");
        let (done1_tx, done1_rx) = mpsc::channel();
        let cb1 = Arc::new(SelfCancelCallback {
            cancel_on_open: true,
            handle: Mutex::new(None),
            events: Mutex::new(Vec::new()),
            failures: Mutex::new(Vec::new()),
            done: done1_tx,
        });
        let h1 = client
            .open_events_stream(&format!("http://{addr1}"), "shf_tok", None, cb1.clone())
            .expect("open 1");
        *cb1.handle.lock().unwrap_or_else(|p| p.into_inner()) = Some(Arc::clone(&h1));
        gate1_tx.send(()).expect("open gate 1");
        done1_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("done 1");
        *cb1.handle.lock().unwrap_or_else(|p| p.into_inner()) = None;
        wait_strong_count_one(&cb1, Duration::from_secs(2));
        assert!(
            cb1.events
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_empty()
        );
        assert!(
            cb1.failures
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_empty()
        );
        rt.block_on(srv1).expect("srv1");

        // Cancel inside on_event(): second event & EOF must not be delivered, no on_failure().
        let listener2 = std::net::TcpListener::bind("127.0.0.1:0").expect("bind 2");
        listener2.set_nonblocking(true).expect("nb");
        let addr2 = listener2.local_addr().expect("addr");
        let (gate2_tx, gate2_rx) = tokio::sync::oneshot::channel::<()>();
        let srv2 = rt.spawn(async move {
            let listener = TcpListener::from_std(listener2).expect("tokio");
            let (mut socket, _) = listener.accept().await.expect("accept");
            let _ = read_http_request(&mut socket).await;
            drop(gate2_rx.await);
            let payload = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\nevent: stored\nid: 1\ndata: {\"kind\":\"stored\",\"seq\":1}\n\nevent: stored\nid: 2\ndata: {\"kind\":\"stored\",\"seq\":2}\n\n";
            drop(socket.write_all(payload.as_bytes()).await);
            drop(socket.shutdown().await);
        });

        let (done2_tx, done2_rx) = mpsc::channel();
        let cb2 = Arc::new(SelfCancelCallback {
            cancel_on_open: false,
            handle: Mutex::new(None),
            events: Mutex::new(Vec::new()),
            failures: Mutex::new(Vec::new()),
            done: done2_tx,
        });
        let h2 = client
            .open_events_stream(&format!("http://{addr2}"), "shf_tok", None, cb2.clone())
            .expect("open 2");
        *cb2.handle.lock().unwrap_or_else(|p| p.into_inner()) = Some(Arc::clone(&h2));
        gate2_tx.send(()).expect("open gate 2");
        done2_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("done 2");
        *cb2.handle.lock().unwrap_or_else(|p| p.into_inner()) = None;
        wait_strong_count_one(&cb2, Duration::from_secs(2));
        assert_eq!(
            cb2.events.lock().unwrap_or_else(|p| p.into_inner()).len(),
            1
        );
        assert!(
            cb2.failures
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_empty()
        );
        rt.block_on(srv2).expect("srv2");
    }

    #[allow(clippy::disallowed_methods)]
    fn wait_strong_count_one<T: ?Sized>(arc: &Arc<T>, timeout: Duration) {
        let start = std::time::Instant::now();
        while Arc::strong_count(arc) > 1 {
            assert!(
                start.elapsed() < timeout,
                "callback Arc strong_count stayed at {} past {timeout:?}",
                Arc::strong_count(arc)
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn sse_watchdog_covers_stalled_headers_stalled_error_body_and_keepalives() {
        let client = ShelfInboxClient::new(true).expect("client");
        let rt = test_runtime();
        let short_timeout = Duration::from_millis(200);

        // 1. Server accepts TCP and never sends response headers -> Timeout.
        let l1 = std::net::TcpListener::bind("127.0.0.1:0").expect("bind 1");
        l1.set_nonblocking(true).expect("nb");
        let addr1 = l1.local_addr().expect("addr");
        let srv1 = rt.spawn(async move {
            let listener = TcpListener::from_std(l1).expect("tokio");
            let (mut socket, _) = listener.accept().await.expect("accept");
            let _ = read_http_request(&mut socket).await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let cb1 = TestSseCallback::new();
        let _h1 = client
            .open_events_stream_with_timeout(
                &format!("http://{addr1}"),
                "shf_tok",
                None,
                cb1.clone(),
                short_timeout,
            )
            .expect("open stalled headers");
        rt.block_on(wait_for(&cb1, |s| !s.failures.is_empty()));
        assert!(matches!(
            cb1.snapshot().failures[0],
            MobileError::Network {
                kind: NetworkErrorKind::Timeout,
                ..
            }
        ));
        wait_strong_count_one(&cb1, Duration::from_secs(1));
        srv1.abort();

        // 2. Server sends HTTP 500 with Content-Length: 100 and partial body -> cancel() drops callback promptly.
        let l2 = std::net::TcpListener::bind("127.0.0.1:0").expect("bind 2");
        l2.set_nonblocking(true).expect("nb");
        let addr2 = l2.local_addr().expect("addr");
        let (sent_tx, sent_rx) = tokio::sync::oneshot::channel::<()>();
        let srv2 = rt.spawn(async move {
            let listener = TcpListener::from_std(l2).expect("tokio");
            let (mut socket, _) = listener.accept().await.expect("accept");
            let _ = read_http_request(&mut socket).await;
            let partial = "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{\"error\":";
            drop(socket.write_all(partial.as_bytes()).await);
            drop(socket.flush().await);
            sent_tx.send(()).expect("notify sent");
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let cb2 = TestSseCallback::new();
        let h2 = client
            .open_events_stream_with_timeout(
                &format!("http://{addr2}"),
                "shf_tok",
                None,
                cb2.clone(),
                Duration::from_secs(5),
            )
            .expect("open stalled 500");
        rt.block_on(async {
            sent_rx.await.expect("partial 500 sent");
            tokio::time::sleep(Duration::from_millis(50)).await;
        });
        assert!(Arc::strong_count(&cb2) > 1);
        h2.cancel();
        wait_strong_count_one(&cb2, Duration::from_secs(1));
        assert!(cb2.snapshot().failures.is_empty());
        srv2.abort();

        // 2b. Stalled HTTP 500 body without cancel() triggers Timeout.
        let l2b = std::net::TcpListener::bind("127.0.0.1:0").expect("bind 2b");
        l2b.set_nonblocking(true).expect("nb");
        let addr2b = l2b.local_addr().expect("addr");
        let srv2b = rt.spawn(async move {
            let listener = TcpListener::from_std(l2b).expect("tokio");
            let (mut socket, _) = listener.accept().await.expect("accept");
            let _ = read_http_request(&mut socket).await;
            let partial = "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{\"error\":";
            drop(socket.write_all(partial.as_bytes()).await);
            drop(socket.flush().await);
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let cb2b = TestSseCallback::new();
        let _h2b = client
            .open_events_stream_with_timeout(
                &format!("http://{addr2b}"),
                "shf_tok",
                None,
                cb2b.clone(),
                short_timeout,
            )
            .expect("open stalled 500 timeout");
        rt.block_on(wait_for(&cb2b, |s| !s.failures.is_empty()));
        assert!(matches!(
            cb2b.snapshot().failures[0],
            MobileError::Network {
                kind: NetworkErrorKind::Timeout,
                ..
            }
        ));
        wait_strong_count_one(&cb2b, Duration::from_secs(1));
        srv2b.abort();

        // 3a. HTTP 200 idles -> Timeout.
        let l3a = std::net::TcpListener::bind("127.0.0.1:0").expect("bind 3a");
        l3a.set_nonblocking(true).expect("nb");
        let addr3a = l3a.local_addr().expect("addr");
        let srv3a = rt.spawn(async move {
            let listener = TcpListener::from_std(l3a).expect("tokio");
            let (mut socket, _) = listener.accept().await.expect("accept");
            let _ = read_http_request(&mut socket).await;
            let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n";
            drop(socket.write_all(head.as_bytes()).await);
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let cb3a = TestSseCallback::new();
        let _h3a = client
            .open_events_stream_with_timeout(
                &format!("http://{addr3a}"),
                "shf_tok",
                None,
                cb3a.clone(),
                short_timeout,
            )
            .expect("open idle 200");
        rt.block_on(wait_for(&cb3a, |s| !s.failures.is_empty()));
        let snap3a = cb3a.snapshot();
        assert!(snap3a.opened);
        assert!(matches!(
            snap3a.failures[0],
            MobileError::Network {
                kind: NetworkErrorKind::Timeout,
                ..
            }
        ));
        srv3a.abort();

        // 3b. HTTP 200 sends `: keepalive\n\n` before deadline -> stays alive and delivers event!
        let l3b = std::net::TcpListener::bind("127.0.0.1:0").expect("bind 3b");
        l3b.set_nonblocking(true).expect("nb");
        let addr3b = l3b.local_addr().expect("addr");
        let srv3b = rt.spawn(async move {
            let listener = TcpListener::from_std(l3b).expect("tokio");
            let (mut socket, _) = listener.accept().await.expect("accept");
            let _ = read_http_request(&mut socket).await;
            let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n";
            drop(socket.write_all(head.as_bytes()).await);
            for _ in 0..6 {
                tokio::time::sleep(Duration::from_millis(80)).await;
                drop(socket.write_all(b": keepalive\n\n").await);
                drop(socket.flush().await);
            }
            let ev = "event: stored\nid: 99\ndata: {\"kind\":\"stored\",\"seq\":99}\n\n";
            drop(socket.write_all(ev.as_bytes()).await);
            drop(socket.flush().await);
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let cb3b = TestSseCallback::new();
        let h3b = client
            .open_events_stream_with_timeout(
                &format!("http://{addr3b}"),
                "shf_tok",
                None,
                cb3b.clone(),
                short_timeout,
            )
            .expect("open keepalive 200");
        rt.block_on(wait_for(&cb3b, |s| !s.events.is_empty()));
        h3b.cancel();
        let snap3b = cb3b.snapshot();
        assert!(snap3b.opened);
        assert!(snap3b.failures.is_empty());
        assert_eq!(snap3b.events[0].seq, Some(99));
        srv3b.abort();
    }

    #[test]
    fn sse_bounded_callback_queue_cancels_cleanly_when_callback_blocks() {
        let rt = RuntimeBuilder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build test runtime");
        let listener_std = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        listener_std.set_nonblocking(true).expect("nb");
        let addr = listener_std.local_addr().expect("addr");

        let srv = rt.spawn(async move {
            let listener = TcpListener::from_std(listener_std).expect("tokio");
            let (mut socket, _) = listener.accept().await.expect("accept");
            let _ = read_http_request(&mut socket).await;
            let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n";
            drop(socket.write_all(head.as_bytes()).await);
            // Flood well beyond SSE_CALLBACK_QUEUE_CAPACITY while the callback thread is blocked.
            for i in 1..=(SSE_CALLBACK_QUEUE_CAPACITY + 64) {
                let frame = format!(
                    "event: stored\nid: {i}\ndata: {{\"kind\":\"stored\",\"seq\":{i}}}\n\n"
                );
                if socket.write_all(frame.as_bytes()).await.is_err() {
                    break;
                }
            }
            drop(socket.flush().await);
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        struct BlockingCb {
            entered: Mutex<Option<mpsc::Sender<()>>>,
            release: Mutex<mpsc::Receiver<()>>,
            events_seen: AtomicBool,
            failed: AtomicBool,
        }
        impl SseEventCallback for BlockingCb {
            fn on_open(&self) {
                if let Some(tx) = self.entered.lock().expect("lock").take() {
                    tx.send(()).expect("notify entered on_open");
                }
                self.release
                    .lock()
                    .expect("lock")
                    .recv_timeout(Duration::from_secs(3))
                    .expect("release callback");
            }
            fn on_event(&self, _event: SseEvent) {
                self.events_seen.store(true, Ordering::SeqCst);
            }
            fn on_revoked(&self) {}
            fn on_forbidden(&self) {}
            fn on_failure(&self, _error: MobileError) {
                self.failed.store(true, Ordering::SeqCst);
            }
        }

        let cb = Arc::new(BlockingCb {
            entered: Mutex::new(Some(entered_tx)),
            release: Mutex::new(release_rx),
            events_seen: AtomicBool::new(false),
            failed: AtomicBool::new(false),
        });
        let client = ShelfInboxClient::new(true).expect("client");
        let handle = client
            .open_events_stream(&format!("http://{addr}"), "shf_tok", None, cb.clone())
            .expect("open sse");
        entered_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("callback should enter on_open");
        // Give the server task a moment to fill the bounded queue and park on tx.send().
        rt.block_on(async { tokio::time::sleep(Duration::from_millis(80)).await });
        // Cancel while tx.send() is waiting on capacity, then release on_open().
        handle.cancel();
        release_tx.send(()).expect("send release");

        rt.block_on(async {
            for _ in 0..150 {
                if Arc::strong_count(&cb) == 1 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        assert_eq!(
            Arc::strong_count(&cb),
            1,
            "callback thread and stream task must release callback promptly on cancel"
        );
        assert!(!cb.events_seen.load(Ordering::SeqCst));
        assert!(!cb.failed.load(Ordering::SeqCst));
        srv.abort();
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn request_cancel_token_aborts_in_flight_rpc_promptly() {
        let rt = test_runtime();
        let listener_std = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        listener_std.set_nonblocking(true).expect("nb");
        let addr = listener_std.local_addr().expect("addr");
        let (accepted_tx, accepted_rx) = mpsc::channel();

        let srv = rt.spawn(async move {
            let listener = TcpListener::from_std(listener_std).expect("tokio");
            let (mut socket, _) = listener.accept().await.expect("accept");
            let _ = read_http_request(&mut socket).await;
            accepted_tx.send(()).expect("notify accepted");
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let client = Arc::new(ShelfInboxClient::new(true).expect("client"));
        let token = Arc::new(RequestCancelToken::new());
        let client_bg = Arc::clone(&client);
        let token_bg = Arc::clone(&token);
        let base_url = format!("http://{addr}");

        let started = std::time::Instant::now();
        let worker = std::thread::spawn(move || {
            client_bg.post_text_clip(
                &base_url,
                "shf_tok",
                "delayed",
                None,
                None,
                false,
                "idem-cancel-1",
                Some(token_bg),
            )
        });

        accepted_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("server accepted request");
        let cancel_started = std::time::Instant::now();
        token.cancel();

        let res = worker.join().expect("worker join");
        let cancel_elapsed = cancel_started.elapsed();
        assert_eq!(res, Err(MobileError::Cancelled));
        assert!(
            cancel_elapsed < Duration::from_millis(200),
            "expected cancellation in < 200ms, took {cancel_elapsed:?} (total {:?})",
            started.elapsed()
        );
        srv.abort();
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn post_trigger_sends_request_id_header_and_body_and_rejects_invalid_id() {
        let rt = test_runtime();
        let listener_std = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        listener_std.set_nonblocking(true).expect("nb");
        let addr = listener_std.local_addr().expect("addr");
        let (req_tx, req_rx) = mpsc::channel::<(String, Vec<u8>)>();

        let srv = rt.spawn(async move {
            let listener = TcpListener::from_std(listener_std).expect("tokio");
            let (mut socket, _) = listener.accept().await.expect("accept");
            let raw = read_http_request(&mut socket).await;
            let sep = raw
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .expect("http header separator");
            let head = String::from_utf8_lossy(&raw[..sep]).into_owned();
            let body = raw[sep + 4..].to_vec();
            req_tx.send((head, body)).expect("send captured");
            let resp_body = r#"{"recorded":true,"deduplicated":true,"seq":77,"event_id":"ev-77","request_id":"req-ffi-1","listener_notified":false,"active_listeners":[],"active_listener_count":0}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                resp_body.len()
            );
            socket
                .write_all(resp.as_bytes())
                .await
                .expect("write response");
            drop(socket.shutdown().await);
        });

        let client = ShelfInboxClient::new(true).expect("client");
        let base_url = format!("http://{addr}");

        // Invalid request_id fails locally before sending any HTTP request.
        assert!(
            client
                .post_trigger(
                    &base_url,
                    "shf_tok",
                    "ask_agent",
                    None,
                    None,
                    false,
                    Some("bad id with spaces".to_string()),
                    None,
                )
                .is_err()
        );

        let resp = client
            .post_trigger(
                &base_url,
                "shf_tok",
                "ask_agent",
                Some("019b5786-a300-70ac-bfdc-9dbf084c5b70".to_string()),
                None,
                false,
                Some("req-ffi-1".to_string()),
                None,
            )
            .expect("trigger succeeds");
        assert!(resp.recorded);
        assert!(resp.deduplicated);
        assert_eq!(resp.seq, Some(77));
        assert_eq!(resp.event_id.as_deref(), Some("ev-77"));
        assert_eq!(resp.request_id.as_deref(), Some("req-ffi-1"));

        let (head, body) = req_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("captured");
        assert!(
            head.to_ascii_lowercase()
                .contains("idempotency-key: req-ffi-1"),
            "missing Idempotency-Key header:\n{head}"
        );
        let parsed: Value = serde_json::from_slice(&body).expect("json body");
        assert_eq!(parsed["request_id"], "req-ffi-1");
        srv.abort();
    }
}
