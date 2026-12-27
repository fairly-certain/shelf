use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::SocketAddr;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use hyper::body::Bytes;
use serde_json::{Value, json};
use shelf_core::{Clock, FakeClock, PrivacyPolicy, WireErrorCode};
use shelf_protocol::{DeviceId, HANDFUL_UTI, HandfulManifest, HandfulMember, ItemId};
use shelf_store::{
    EVENT_KIND_ERASED, EVENT_KIND_PASTED, InboxCapability, InboxTokenScope, IngestMeta,
    IngestOptions, IngestOutcome, IngestSourceApp, ItemReadStatus, RawRepresentation,
    RevokeInboxOutcome, ShelfStore, StoreConfig, embed_input_for_item, embed_text_hash,
    ingest_clipboard_items_with_provenance, quantise_int8,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio::time::timeout;

use crate::content::PLAIN_TEXT;

use super::auth::parse_query_params;
use super::multipart::{extract_multipart_boundary, parse_disposition_name, parse_multipart_clip};
use super::projection::short_id;
use super::sse::{SSE_SEND_TIMEOUT, sse_send_bounded_with_timeout};
use super::{
    InboxState, MAX_MULTIPART_HEADER_BYTES, MAX_MULTIPART_PARTS, run_inbox_command, run_serve,
    serve_inbox,
};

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
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n");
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
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x10,
        0xA9, 0xB8, 0xF3, 0x1F, 0x00, 0x04, 0x74, 0x02, 0x68, 0x62, 0x8A, 0xEA, 0xC3, 0x00, 0x00,
        0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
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

    // General bucket has burst 40.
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
        spawn_test_server_with_sense(dir.path(), Arc::clone(&clock), Some(sock_path.clone())).await;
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

    let text = read_sse_until(&mut s1, &mut buf1, "event: stored", Duration::from_secs(3)).await;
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
    let replay = read_sse_until(&mut sr, &mut bufr, "event: stored", Duration::from_secs(3)).await;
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
fn failed_bind_leaves_existing_public_url_and_listen_port_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let device = DeviceId::new("box");
    let store =
        ShelfStore::open(&StoreConfig::new(dir.path().to_path_buf()), device.clone()).unwrap();
    store
        .set_inbox_public_url(Some("https://existing.example.ts.net:8445"))
        .unwrap();
    store.set_inbox_listen_port(Some(47832)).unwrap();
    drop(store);

    // Occupy a loopback port so `run_serve` fails during `TcpListener::bind`.
    let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let occupied_addr = occupied.local_addr().unwrap();

    let err_set = run_serve(
        dir.path(),
        &device,
        &[
            "--bind".to_owned(),
            occupied_addr.to_string(),
            "--public-url".to_owned(),
            "https://replacement.example.ts.net:9443".to_owned(),
        ],
    )
    .unwrap_err();
    assert_eq!(err_set.code, WireErrorCode::Internal);

    let err_clear = run_serve(
        dir.path(),
        &device,
        &[
            "--bind".to_owned(),
            occupied_addr.to_string(),
            "--clear-public-url".to_owned(),
        ],
    )
    .unwrap_err();
    assert_eq!(err_clear.code, WireErrorCode::Internal);

    let verify = ShelfStore::open(&StoreConfig::new(dir.path().to_path_buf()), device).unwrap();
    assert_eq!(
        verify.get_inbox_public_url().unwrap().as_deref(),
        Some("https://existing.example.ts.net:8445")
    );
    assert_eq!(verify.get_inbox_listen_port().unwrap(), Some(47832));
}

#[test]
fn clear_public_url_clears_after_bind_and_rejects_conflict() {
    let dir = tempfile::tempdir().unwrap();
    let device = DeviceId::new("box");
    let store =
        ShelfStore::open(&StoreConfig::new(dir.path().to_path_buf()), device.clone()).unwrap();
    store
        .set_inbox_public_url(Some("https://existing.example.ts.net:8445"))
        .unwrap();
    drop(store);

    // Mutual exclusion with `--public-url` fails before mutating SQLite.
    let conflict = run_serve(
        dir.path(),
        &device,
        &[
            "--bind".to_owned(),
            "127.0.0.1:0".to_owned(),
            "--public-url".to_owned(),
            "https://other.example.ts.net:8445".to_owned(),
            "--clear-public-url".to_owned(),
        ],
    )
    .unwrap_err();
    assert_eq!(conflict.code, WireErrorCode::InvalidArgument);

    let check =
        ShelfStore::open(&StoreConfig::new(dir.path().to_path_buf()), device.clone()).unwrap();
    assert_eq!(
        check.get_inbox_public_url().unwrap().as_deref(),
        Some("https://existing.example.ts.net:8445")
    );
    drop(check);

    // Once bound, `--clear-public-url` clears the URL and persists the bound port.
    let served = run_serve(
        dir.path(),
        &device,
        &[
            "--bind".to_owned(),
            "127.0.0.1:0".to_owned(),
            "--clear-public-url".to_owned(),
            "--duration-secs".to_owned(),
            "0".to_owned(),
        ],
    )
    .unwrap();
    let bound_port = served["bind"]
        .as_str()
        .unwrap()
        .parse::<SocketAddr>()
        .unwrap()
        .port();

    let after_clear =
        ShelfStore::open(&StoreConfig::new(dir.path().to_path_buf()), device.clone()).unwrap();
    assert_eq!(after_clear.get_inbox_public_url().unwrap(), None);
    assert_eq!(
        after_clear.get_inbox_listen_port().unwrap(),
        Some(bound_port)
    );
    drop(after_clear);

    // Setting `--public-url` on a succeeding bind persists both URL and new bound port.
    let served2 = run_serve(
        dir.path(),
        &device,
        &[
            "--bind".to_owned(),
            "127.0.0.1:0".to_owned(),
            "--public-url".to_owned(),
            "https://fresh.example.ts.net:8445/".to_owned(),
            "--duration-secs".to_owned(),
            "0".to_owned(),
        ],
    )
    .unwrap();
    let bound_port2 = served2["bind"]
        .as_str()
        .unwrap()
        .parse::<SocketAddr>()
        .unwrap()
        .port();

    let after_set = ShelfStore::open(&StoreConfig::new(dir.path().to_path_buf()), device).unwrap();
    assert_eq!(
        after_set.get_inbox_public_url().unwrap().as_deref(),
        Some("https://fresh.example.ts.net:8445")
    );
    assert_eq!(
        after_set.get_inbox_listen_port().unwrap(),
        Some(bound_port2)
    );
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

#[test]
fn multipart_and_http_parser_stress_tests() {
    let boundary = "BOUNDARY";

    // 1. Boundary prefix repeated 3,500 times (~56 KiB, under MAX_MULTIPART_FIELD_BYTES) inside
    // text payload (linear scan, no truncation), plus 5,000 repeats (> 64 KiB) cleanly returning 413.
    let mut payload = String::with_capacity(3_500 * 16);
    for _ in 0..3_500 {
        payload.push_str("--BOUNDARY_MORE\n");
    }
    let body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"text\"\r\n\r\n{payload}\r\n--{boundary}--\r\n"
    );
    let parsed = parse_multipart_clip(boundary, body.as_bytes(), None, None, false, None).unwrap();
    let got = String::from_utf8(parsed.representations[0].bytes.clone()).unwrap();
    assert_eq!(got, payload.trim());

    let mut oversized = String::with_capacity(5_000 * 16);
    for _ in 0..5_000 {
        oversized.push_str("--BOUNDARY_MORE\n");
    }
    let oversized_body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"text\"\r\n\r\n{oversized}\r\n--{boundary}--\r\n"
    );
    let err = parse_multipart_clip(boundary, oversized_body.as_bytes(), None, None, false, None)
        .err()
        .expect("oversized text field must return 413");
    assert_eq!(err.0, http::StatusCode::PAYLOAD_TOO_LARGE);

    // 2. Malformed / missing CRLF and unterminated part return clean 400 errors.
    let no_eol = format!("--{boundary}Content-Disposition: form-data; name=\"text\"\r\n\r\nhi");
    let err = parse_multipart_clip(boundary, no_eol.as_bytes(), None, None, false, None)
        .err()
        .expect("missing EOL after boundary must error");
    assert_eq!(err.0, http::StatusCode::BAD_REQUEST);

    let unterminated = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"text\"\r\n\r\nno closing boundary"
    );
    let err = parse_multipart_clip(boundary, unterminated.as_bytes(), None, None, false, None)
        .err()
        .expect("unterminated part must error");
    assert_eq!(err.0, http::StatusCode::BAD_REQUEST);

    // 3. Deeply repeated header params (`; a="b"` x 500) parse linearly without panicking.
    let mut hdr = String::from("Content-Disposition: form-data");
    for _ in 0..500 {
        hdr.push_str("; a=\"b\"");
    }
    hdr.push_str("; name=\"text\"");
    assert_eq!(parse_disposition_name(&hdr).as_deref(), Some("text"));

    // 4. Invalid percent-encoding sequences return clean errors.
    for bad in ["q=%", "q=%2", "q=%ZZ", "q=%G0", "q=%FF"] {
        assert!(
            parse_query_params(bad).is_err(),
            "expected error for malformed query {bad:?}"
        );
    }

    // 5. Oversized part counts (> MAX_MULTIPART_PARTS) return clean 400 errors.
    let mut too_many = Vec::new();
    for idx in 0..=MAX_MULTIPART_PARTS {
        too_many.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"extra_{idx}\"\r\n\r\nv\r\n"
            )
            .as_bytes(),
        );
    }
    too_many.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    let err = parse_multipart_clip(boundary, &too_many, None, None, false, None)
        .err()
        .expect("oversized multipart part count must error");
    assert_eq!(err.0, http::StatusCode::BAD_REQUEST);
    assert!(err.1.contains(&MAX_MULTIPART_PARTS.to_string()));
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
        .record_trigger_event_with_detail("summarise", None, Some("Phone A"), None, clock.as_ref())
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
    let (st, _, body) = http_call(addr, "GET", "/me", Some(&custom.token), None, &[], b"").await;
    assert_eq!(st, 200);
    let me: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(me["device"], "Trigger Only");
    assert_eq!(me["capabilities"], json!(["trigger"]));
    assert_eq!(me["max_age_secs"], 3600);

    // 403 and /now both expose capabilities.
    let (st, _, body) = http_call(addr, "GET", "/now", Some(&custom.token), None, &[], b"").await;
    assert_eq!(st, 403);
    let err403: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(err403["capabilities"], json!(["trigger"]));

    let (st, _, body) = http_call(addr, "GET", "/now", Some(&dev_a.token), None, &[], b"").await;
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
    let replay_c = read_sse_until(&mut sc, &mut bufc, &sentinel_id, Duration::from_secs(3)).await;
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
    assert_eq!(SSE_SEND_TIMEOUT, Duration::from_secs(5));
    let (tx, _rx) = mpsc::channel::<Bytes>(1);
    // Fill the channel and never drain it.
    tx.send(Bytes::from_static(b"fill")).await.unwrap();
    let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);

    let test_timeout = Duration::from_millis(150);
    let start = tokio::time::Instant::now();
    let sent = sse_send_bounded_with_timeout(
        &tx,
        &mut shutdown_rx,
        Bytes::from_static(b"data: slow\n\n"),
        test_timeout,
    )
    .await;
    assert!(!sent, "full slow SSE channel must time out");
    assert!(start.elapsed() >= test_timeout.saturating_sub(Duration::from_millis(25)));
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

    let (st, _, now_body) = http_call(addr, "GET", "/now", Some(&tok.token), None, &[], b"").await;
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

    let (st, _, now_body) = http_call(addr, "GET", "/now", Some(&tok.token), None, &[], b"").await;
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

fn is_hyphenated_uuid(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (i, &b) in bytes.iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if b != b'-' {
                return false;
            }
        } else if !b.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

fn parse_sse_frames(raw: &str) -> Vec<Value> {
    let mut frames = Vec::new();
    for block in raw.split("\n\n") {
        let mut id = String::new();
        let mut event = String::new();
        let mut data = String::new();
        for line in block.lines() {
            if line.starts_with(':') || line.is_empty() {
                continue;
            }
            if let Some(rest) = line.strip_prefix("id:") {
                id = rest.trim().to_owned();
            } else if let Some(rest) = line.strip_prefix("event:") {
                event = rest.trim().to_owned();
            } else if let Some(rest) = line.strip_prefix("data:") {
                if !data.is_empty() {
                    data.push('\n');
                }
                data.push_str(rest.trim());
            }
        }
        if !event.is_empty() {
            frames.push(json!({
                "event": event,
                "id": id,
                "data": data,
            }));
        }
    }
    frames
}

fn is_short_id(s: &str) -> bool {
    let b = s.as_bytes();
    (b.len() == 8 && b.iter().all(u8::is_ascii_hexdigit))
        || (b.len() == 12
            && b[8] == b'-'
            && b[..8].iter().all(u8::is_ascii_hexdigit)
            && b[9..].iter().all(u8::is_ascii_hexdigit))
}

fn is_event_id(s: &str) -> bool {
    s.strip_prefix("ev-").is_some_and(|rest| {
        (!rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
            || (rest.len() == 16
                && rest
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
    })
}

fn is_offer_id(s: &str) -> bool {
    s.strip_prefix("off_")
        .or_else(|| s.strip_prefix("hof_"))
        .or_else(|| s.strip_prefix("ho_"))
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn normalise_handful_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut token = String::new();
    let flush = |tok: &mut String, dest: &mut String| {
        if tok.is_empty() {
            return;
        }
        if is_hyphenated_uuid(tok) {
            dest.push_str("<UUID>");
        } else if is_short_id(tok) {
            dest.push_str("<SHORT_ID>");
        } else {
            dest.push_str(tok);
        }
        tok.clear();
    };
    for ch in s.chars() {
        if ch.is_ascii_hexdigit() || ch == '-' {
            token.push(ch);
        } else {
            flush(&mut token, &mut out);
            out.push(ch);
        }
    }
    flush(&mut token, &mut out);
    out
}

fn normalise_contract_value(key: Option<&str>, value: &Value) -> Value {
    match value {
        Value::Null | Value::Bool(_) => value.clone(),
        Value::Number(n) => {
            if n.is_u64() {
                if key.is_some_and(|k| k.ends_with("_ms")) {
                    return Value::String("<MS>".to_owned());
                }
                if matches!(key, Some("seq" | "current_seq")) {
                    return Value::String("<SEQ>".to_owned());
                }
            }
            value.clone()
        }
        Value::String(s) => {
            if is_hyphenated_uuid(s) {
                return Value::String("<UUID>".to_owned());
            }
            if key == Some("short_id") && is_short_id(s) {
                return Value::String("<SHORT_ID>".to_owned());
            }
            if key == Some("event_id") && is_event_id(s) {
                return Value::String("<EVENT_ID>".to_owned());
            }
            if key == Some("offer_id") && is_offer_id(s) {
                return Value::String("<OFFER_ID>".to_owned());
            }
            if key == Some("id") && !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
                return Value::String("<SEQ_STR>".to_owned());
            }
            if matches!(key, Some("text" | "preview_text")) && s.starts_with("Handful") {
                return Value::String(normalise_handful_text(s));
            }
            value.clone()
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| normalise_contract_value(None, item))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), normalise_contract_value(Some(k.as_str()), v)))
                .collect(),
        ),
    }
}

fn assert_json_contract_matches(path: &str, actual: &Value, expected: &Value) {
    let norm_actual = normalise_contract_value(None, actual);
    let norm_expected = normalise_contract_value(None, expected);
    assert_eq!(
        norm_actual,
        norm_expected,
        "{path}: contract mismatch\n  actual:   {}\n  expected: {}",
        serde_json::to_string_pretty(&norm_actual).unwrap(),
        serde_json::to_string_pretty(&norm_expected).unwrap(),
    );
}

#[expect(
    clippy::disallowed_methods,
    reason = "test fixture generator gated on SHELF_WRITE_CONTRACTS=1"
)]
fn write_fixture_if_requested(dir: &Path, name: &str, value: &Value) {
    let pretty = serde_json::to_string_pretty(value).unwrap() + "\n";
    let path = dir.join(name);
    if std::env::var("SHELF_WRITE_CONTRACTS").as_deref() == Ok("1") {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(&path, pretty).unwrap();
    }
}

#[tokio::test]
async fn golden_wire_contracts_match_checked_in_fixtures() {
    let contracts_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../contracts/inbox-v2");
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(FakeClock::new(1_766_700_000_000));
    let mut store = ShelfStore::open(
        &StoreConfig::new(dir.path().to_path_buf()),
        DeviceId::new("box"),
    )
    .unwrap();
    let tok = store
        .create_inbox_token("Contract Phone", InboxTokenScope::ReadWrite, clock.as_ref())
        .unwrap();

    let (addr, tx, handle) = spawn_test_server(dir.path(), Arc::clone(&clock)).await;

    // Register an active wildcard trigger listener so GET /me and POST /trigger reflect it.
    let reg = store
        .register_trigger_listener(None, "Contract Agent", &[], 300, Some(4242), clock.as_ref())
        .unwrap();
    assert!(matches!(
        reg,
        shelf_store::RegisterListenerOutcome::Registered(_)
    ));

    // 1. GET /me
    let (st, _, me_bytes) = http_call(addr, "GET", "/me", Some(&tok.token), None, &[], b"").await;
    assert_eq!(st, 200);
    let me_val: Value = serde_json::from_slice(&me_bytes).unwrap();
    assert_eq!(
        me_val["trigger_listeners"],
        json!([{ "name": "Contract Agent", "actions": [] }])
    );

    // 2. POST /clip (single text clip with title + source_url)
    let (st, _, post_clip_bytes) = http_call(
        addr,
        "POST",
        "/clip",
        Some(&tok.token),
        Some("text/plain; charset=utf-8"),
        &[
            ("X-Shelf-Title", "Golden note"),
            ("X-Shelf-Source-URL", "https://example.com/golden"),
        ],
        b"hello golden world",
    )
    .await;
    assert_eq!(st, 201);
    let post_clip_val: Value = serde_json::from_slice(&post_clip_bytes).unwrap();
    let text_id = post_clip_val["item"]["id"].as_str().unwrap().to_owned();

    // 3. GET /now
    let (st, _, now_bytes) = http_call(addr, "GET", "/now", Some(&tok.token), None, &[], b"").await;
    assert_eq!(st, 200);
    let now_val: Value = serde_json::from_slice(&now_bytes).unwrap();

    // 4. GET /search?q=golden&mode=exact
    let (st, _, search_bytes) = http_call(
        addr,
        "GET",
        "/search?q=golden&mode=exact",
        Some(&tok.token),
        None,
        &[],
        b"",
    )
    .await;
    assert_eq!(st, 200);
    let search_val: Value = serde_json::from_slice(&search_bytes).unwrap();
    assert!(search_val["items"][0].get("text").is_none());
    assert!(
        !search_val["items"][0]["preview_text"]
            .as_str()
            .unwrap()
            .is_empty()
    );

    // 5. GET /item/:id (text)
    let (st, _, item_text_bytes) = http_call(
        addr,
        "GET",
        &format!("/item/{text_id}"),
        Some(&tok.token),
        None,
        &[],
        b"",
    )
    .await;
    assert_eq!(st, 200);
    let item_text_val: Value = serde_json::from_slice(&item_text_bytes).unwrap();

    // 6. POST /clip (batch handful: true)
    clock.advance(1_000);
    let batch_req = json!({
        "handful": true,
        "title": "Golden handful",
        "items": [
            { "text": "golden log entry", "role": "log" },
            { "text": "golden note entry", "role": "note" }
        ]
    })
    .to_string();
    let (st, _, post_batch_bytes) = http_call(
        addr,
        "POST",
        "/clip",
        Some(&tok.token),
        Some("application/json"),
        &[],
        batch_req.as_bytes(),
    )
    .await;
    assert_eq!(st, 201);
    let post_batch_val: Value = serde_json::from_slice(&post_batch_bytes).unwrap();
    let handful_id = post_batch_val["handful"]["item"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let second_member_id = post_batch_val["items"][1]["item"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let post_batch_hf_text = post_batch_val["handful"]["item"]["text"].as_str().unwrap();
    let post_batch_hf_preview = post_batch_val["handful"]["item"]["preview_text"]
        .as_str()
        .unwrap();
    for field in [post_batch_hf_text, post_batch_hf_preview] {
        assert!(
            !field.contains("golden log entry") && !field.contains("golden note entry"),
            "handful summary leaked member preview text: {field:?}"
        );
    }

    // 7. POST /handoff
    let (st, _, handoff_bytes) = http_call(
        addr,
        "POST",
        "/handoff",
        Some(&tok.token),
        Some("application/json"),
        &[],
        json!({ "item_id": text_id, "to_device": "MacBook", "ttl_secs": 300 })
            .to_string()
            .as_bytes(),
    )
    .await;
    assert_eq!(st, 201);
    let handoff_val: Value = serde_json::from_slice(&handoff_bytes).unwrap();
    assert!(
        is_hyphenated_uuid(handoff_val["item_id"].as_str().unwrap()),
        "handoff item_id must be hyphenated UUID"
    );

    // 7b. POST /trigger (delivered to active listener)
    let (st, _, trig_delivered_bytes) = http_call(
        addr,
        "POST",
        "/trigger",
        Some(&tok.token),
        Some("application/json"),
        &[],
        json!({ "action": "ask_agent", "item_id": text_id, "require_listener": true })
            .to_string()
            .as_bytes(),
    )
    .await;
    assert_eq!(st, 201);
    let trig_delivered_val: Value = serde_json::from_slice(&trig_delivered_bytes).unwrap();
    assert_eq!(trig_delivered_val["recorded"], true);
    assert_eq!(trig_delivered_val["listener_notified"], false);
    assert_eq!(trig_delivered_val["desktop_notified"], false);
    assert_eq!(trig_delivered_val["active_listener_count"], 1);

    // 7c. POST /trigger (no listener active -> 200 OK, recorded: false)
    assert_eq!(
        store.unregister_trigger_listener("Contract Agent").unwrap(),
        1
    );
    let (st, _, trig_none_bytes) = http_call(
        addr,
        "POST",
        "/trigger",
        Some(&tok.token),
        Some("application/json"),
        &[],
        json!({ "action": "ask_agent", "item_id": text_id, "require_listener": true })
            .to_string()
            .as_bytes(),
    )
    .await;
    assert_eq!(st, 200);
    let trig_none_val: Value = serde_json::from_slice(&trig_none_bytes).unwrap();
    assert_eq!(trig_none_val["recorded"], false);
    assert_eq!(trig_none_val["listener_notified"], false);
    assert_eq!(trig_none_val["active_listener_count"], 0);

    // Record `used` and erase the second handful member so GET /item/:id yields 1 ok + 1 missing
    // and SSE replay contains stored, used, erased, and handoff_offered.
    store
        .record_kind_event(
            clock.now_unix_ms(),
            Some(ItemId::from_str(&text_id).unwrap()),
            "used",
            Some("Contract Phone"),
            Some("Contract Phone"),
        )
        .unwrap();
    let erased = store
        .erase_item(ItemId::from_str(&second_member_id).unwrap(), clock.as_ref())
        .unwrap();
    assert_eq!(erased.erased, 1);
    store
        .record_kind_event(
            clock.now_unix_ms(),
            Some(ItemId::from_str(&second_member_id).unwrap()),
            EVENT_KIND_ERASED,
            None,
            None,
        )
        .unwrap();

    // 8. GET /item/:id (handful with 1 ok + 1 missing member)
    let (st, _, item_handful_bytes) = http_call(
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
    let item_handful_val: Value = serde_json::from_slice(&item_handful_bytes).unwrap();
    let item_hf_text = item_handful_val["text"].as_str().unwrap();
    let item_hf_preview = item_handful_val["preview_text"].as_str().unwrap();
    for field in [item_hf_text, item_hf_preview] {
        assert!(
            !field.contains("golden log entry") && !field.contains("golden note entry"),
            "expanded handful summary leaked member preview text: {field:?}"
        );
    }
    let hf_members = item_handful_val["handful_members"].as_array().unwrap();
    assert_eq!(hf_members.len(), 2);
    assert_eq!(hf_members[0]["status"], "ok");
    assert_eq!(hf_members[1]["status"], "missing");
    for m in hf_members {
        assert!(
            is_hyphenated_uuid(m["item_id"].as_str().unwrap()),
            "handful member item_id must be hyphenated UUID"
        );
    }

    // 9. GET /events SSE frames covering stored, used, erased, handoff_offered, and reset.
    let (st, _, mut sse_stream, mut sse_buf) =
        open_sse(addr, "/events", &tok.token, Some("0")).await;
    assert_eq!(st, 200);
    let sse_raw = read_sse_until(
        &mut sse_stream,
        &mut sse_buf,
        "event: erased",
        Duration::from_secs(3),
    )
    .await;
    drop(sse_stream);
    let parsed_frames = parse_sse_frames(&sse_raw);
    let pick_frame = |name: &str| {
        parsed_frames
            .iter()
            .find(|f| f["event"] == name)
            .unwrap_or_else(|| panic!("missing SSE event {name:?} in:\n{sse_raw}"))
            .clone()
    };

    // Trigger a real `event: reset` after purging events.
    store.clear_events().unwrap();
    let (st, _, mut reset_stream, mut reset_buf) =
        open_sse(addr, "/events", &tok.token, Some("1")).await;
    assert_eq!(st, 200);
    let reset_raw = read_sse_until(
        &mut reset_stream,
        &mut reset_buf,
        "event: reset",
        Duration::from_secs(3),
    )
    .await;
    drop(reset_stream);
    let reset_frame = parse_sse_frames(&reset_raw)
        .into_iter()
        .find(|f| f["event"] == "reset")
        .expect("expected real event: reset frame");

    let sse_val = Value::Array(vec![
        pick_frame("stored"),
        pick_frame("used"),
        pick_frame("erased"),
        pick_frame("handoff_offered"),
        reset_frame,
    ]);

    let fixtures: [(&str, &Value); 10] = [
        ("me.json", &me_val),
        ("now.json", &now_val),
        ("search.json", &search_val),
        ("item_text.json", &item_text_val),
        ("item_handful.json", &item_handful_val),
        ("post_clip.json", &post_clip_val),
        ("post_batch_handful.json", &post_batch_val),
        ("handoff.json", &handoff_val),
        ("trigger_delivered.json", &trig_delivered_val),
        ("trigger_no_listener.json", &trig_none_val),
    ];

    for (name, actual) in fixtures {
        write_fixture_if_requested(&contracts_dir, name, actual);
        let fixture_path = contracts_dir.join(name);
        let raw = std::fs::read_to_string(&fixture_path)
            .unwrap_or_else(|e| panic!("missing fixture {}: {e}", fixture_path.display()));
        let expected: Value = serde_json::from_str(&raw)
            .unwrap_or_else(|e| panic!("invalid JSON fixture {}: {e}", fixture_path.display()));
        assert_json_contract_matches(name, actual, &expected);
    }

    // Verify SSE frames strictly (normalising only monotonic `id` and variable fields inside `data`).
    write_fixture_if_requested(&contracts_dir, "sse_events.json", &sse_val);
    let expected_sse: Value = serde_json::from_str(
        &std::fs::read_to_string(contracts_dir.join("sse_events.json")).unwrap(),
    )
    .unwrap();
    let actual_frames = sse_val.as_array().unwrap();
    let expected_frames = expected_sse.as_array().unwrap();
    assert_eq!(
        actual_frames.len(),
        expected_frames.len(),
        "sse_events length"
    );
    for (idx, (a_frame, e_frame)) in actual_frames.iter().zip(expected_frames.iter()).enumerate() {
        assert_eq!(a_frame["event"], e_frame["event"], "sse[{idx}].event");
        assert_eq!(
            normalise_contract_value(Some("id"), &a_frame["id"]),
            normalise_contract_value(Some("id"), &e_frame["id"]),
            "sse[{idx}].id"
        );
        let a_data: Value = serde_json::from_str(a_frame["data"].as_str().unwrap()).unwrap();
        let e_data: Value = serde_json::from_str(e_frame["data"].as_str().unwrap()).unwrap();
        assert_json_contract_matches(&format!("sse[{idx}].data"), &a_data, &e_data);
    }

    tx.send_replace(true);
    handle.await.unwrap();
}

#[tokio::test]
async fn handful_batch_item_two_idempotency_conflict_rolls_back_all_writes() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(FakeClock::new(1_766_700_000_000));
    let mut store = ShelfStore::open(
        &StoreConfig::new(dir.path().to_path_buf()),
        DeviceId::new("box"),
    )
    .unwrap();
    let tok = store
        .create_inbox_token("Rollback Phone", InboxTokenScope::ReadWrite, clock.as_ref())
        .unwrap();
    let (addr, tx, handle) = spawn_test_server(dir.path(), Arc::clone(&clock)).await;

    // Pre-seed a clip under `shared-item-key`.
    let (st, _, _) = http_call(
        addr,
        "POST",
        "/clip",
        Some(&tok.token),
        Some("text/plain"),
        &[("X-Shelf-Idempotency-Key", "shared-item-key")],
        b"original-item-two",
    )
    .await;
    assert_eq!(st, 201);

    // Send a brand-new handful batch where item 1 is new and item 2 collides on `shared-item-key`.
    let conflicting_batch = json!({
        "handful": true,
        "title": "Rollback handful",
        "items": [
            { "text": "rollback-item-one-never-stored", "role": "log" },
            { "text": "conflicting-item-two-payload", "role": "note", "idempotency_key": "shared-item-key" }
        ]
    })
    .to_string();
    let (st, _, _) = http_call(
        addr,
        "POST",
        "/clip",
        Some(&tok.token),
        Some("application/json"),
        &[("X-Shelf-Idempotency-Key", "fresh-batch-key")],
        conflicting_batch.as_bytes(),
    )
    .await;
    assert_eq!(st, 409);

    // ZERO clips from the failed batch (neither item 1 nor the Handful) may exist in SQLite.
    let all_items = store
        .search(&shelf_core::ParsedQuery::default(), 50, 0)
        .unwrap();
    assert_eq!(
        all_items.items.len(),
        1,
        "expected only the pre-seeded clip, found: {:?}",
        all_items
            .items
            .iter()
            .map(|i| (&i.title, &i.preview_text))
            .collect::<Vec<_>>()
    );
    assert_eq!(all_items.items[0].preview_text, "original-item-two");

    // Re-using `fresh-batch-key` with a valid payload succeeds because the rolled-back batch left no receipt.
    let valid_batch = json!({
        "handful": true,
        "title": "Retry handful",
        "items": [
            { "text": "rollback-item-one-never-stored", "role": "log" },
            { "text": "valid-item-two-payload", "role": "note", "idempotency_key": "other-item-key" }
        ]
    })
    .to_string();
    let (st, _, _) = http_call(
        addr,
        "POST",
        "/clip",
        Some(&tok.token),
        Some("application/json"),
        &[("X-Shelf-Idempotency-Key", "fresh-batch-key")],
        valid_batch.as_bytes(),
    )
    .await;
    assert_eq!(st, 201);

    tx.send_replace(true);
    handle.await.unwrap();
}

#[tokio::test]
async fn policy_and_handful_projection_parity_between_store_ops_and_inbox() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(FakeClock::new(1_766_700_000_000));
    let mut store = ShelfStore::open(
        &StoreConfig::new(dir.path().to_path_buf()),
        DeviceId::new("box"),
    )
    .unwrap();

    let mut policy = store.load_agent_policy().unwrap();
    policy.allow_read = true;
    policy.blocked_bundles.insert("com.blocked.app".to_owned());
    store.save_agent_policy(&policy).unwrap();

    let tok = store
        .create_inbox_token("Parity Phone", InboxTokenScope::ReadOnly, clock.as_ref())
        .unwrap();

    let visible_text = "parity-visible-member-content";
    let local_secret = "parity-local-only-secret-never-leak";
    let blocked_secret = "parity-blocked-bundle-secret-never-leak";
    let deleted_secret = "parity-soft-deleted-secret-never-leak";

    let visible_id = store_text(&mut store, clock.as_ref(), visible_text, false, false, None);
    let local_id = store_text(&mut store, clock.as_ref(), local_secret, false, true, None);
    let blocked_id = store_text(
        &mut store,
        clock.as_ref(),
        blocked_secret,
        false,
        false,
        Some("com.blocked.app"),
    );
    let deleted_id = store_text(
        &mut store,
        clock.as_ref(),
        deleted_secret,
        false,
        false,
        None,
    );
    let _ = store.hide_item(deleted_id, clock.as_ref()).unwrap();

    let manifest = HandfulManifest::new(
        Some("Parity bundle".to_owned()),
        vec![
            HandfulMember {
                item_id: visible_id,
                role: Some("note".to_owned()),
            },
            HandfulMember {
                item_id: local_id,
                role: Some("local".to_owned()),
            },
            HandfulMember {
                item_id: blocked_id,
                role: Some("blocked".to_owned()),
            },
            HandfulMember {
                item_id: deleted_id,
                role: Some("deleted".to_owned()),
            },
        ],
    )
    .unwrap();
    let manifest_json = manifest.to_json_bytes().unwrap();
    let plain_summary = format!(
        "Handful: Parity bundle (4 items)\n\
         1. [note] {} (text)\n\
         2. [local] {} (text)\n\
         3. [blocked] {} (text)\n\
         4. [deleted] {} (text)\n",
        short_id(visible_id),
        short_id(local_id),
        short_id(blocked_id),
        short_id(deleted_id),
    );
    let res = ingest_clipboard_items_with_provenance(
        &mut store,
        &[vec![
            RawRepresentation {
                uti: PLAIN_TEXT.to_owned(),
                bytes: plain_summary.into_bytes(),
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
                title_override: Some("Parity bundle".to_owned()),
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
    let handful_id = handful_item.id.to_string();

    // 1. Direct ShelfStore::resolve_handful_for_policy projection.
    let projected = store
        .resolve_handful_for_policy(&handful_item, &policy, None)
        .unwrap()
        .expect("valid handful manifest");
    assert_eq!(projected.members.len(), 4);
    assert!(matches!(
        projected.members[0].status,
        ItemReadStatus::Visible(ref it) if it.id == visible_id && it.preview_text.contains(visible_text)
    ));
    assert_eq!(projected.members[1].status, ItemReadStatus::Denied);
    assert_eq!(projected.members[2].status, ItemReadStatus::Denied);
    assert_eq!(projected.members[3].status, ItemReadStatus::Missing);

    // 2. ops.rs agent `get` projection.
    let fake = shelf_platform::FakePlatform::new();
    let mut ops = crate::ops::ShelfOps {
        store: &mut store,
        clipboard: &fake,
        injector: &fake,
        clock: clock.as_ref(),
        data_dir: dir.path().to_path_buf(),
        device_id: DeviceId::new("box"),
        agent_name: "parity-agent".to_owned(),
        explicit_agent: true,
    };
    let got = ops.get(&handful_id, None).unwrap();
    let ops_members = got.handful_members.as_ref().expect("expanded members");
    assert_eq!(ops_members.len(), 4);
    assert_eq!(ops_members[0].status, "ok");
    assert_eq!(ops_members[0].text.as_deref(), Some(visible_text));
    for member in &ops_members[1..] {
        assert_eq!(member.status, "missing");
        assert!(member.text.is_none());
        assert!(member.preview_text.is_none());
    }
    let ops_json = serde_json::to_string(&got).unwrap();
    assert!(ops_json.contains(visible_text));
    for secret in [local_secret, blocked_secret, deleted_secret] {
        assert!(
            !ops_json.contains(secret),
            "ops.get leaked forbidden member content: {secret}"
        );
    }

    // Soft-deleted local-only clip must return NotFound (exit 3) through both cold ops.get and
    // shared store projection (matching warm shelf.sock Get/Copy with no existence oracle).
    assert!(ops.store.hide_item(local_id, clock.as_ref()).unwrap());
    assert_eq!(
        ops.store
            .project_item_for_policy(local_id, &policy, None)
            .unwrap(),
        shelf_store::ItemReadStatus::Missing
    );
    let deleted_private_err = ops.get(&local_id.to_string(), None).unwrap_err();
    assert_eq!(
        deleted_private_err.code,
        shelf_core::WireErrorCode::NotFound
    );
    drop(ops);
    drop(store);

    // 3. HTTP GET /item/:id projection.
    let (addr, tx, handle) = spawn_test_server(dir.path(), Arc::clone(&clock)).await;
    let (st, _, body) = http_call(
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
    let body_str = String::from_utf8(body).unwrap();
    let http_val: Value = serde_json::from_str(&body_str).unwrap();
    let http_members = http_val["handful_members"].as_array().unwrap();
    assert_eq!(http_members.len(), 4);
    assert_eq!(http_members[0]["status"], "ok");
    assert_eq!(http_members[0]["item"]["preview_text"], visible_text);
    for member in &http_members[1..] {
        assert_eq!(member["status"], "missing");
        assert!(member.get("item").is_none());
    }
    assert!(body_str.contains(visible_text));
    for secret in [local_secret, blocked_secret, deleted_secret] {
        assert!(
            !body_str.contains(secret),
            "HTTP GET /item/:id leaked forbidden member content: {secret}"
        );
    }

    tx.send_replace(true);
    handle.await.unwrap();
}

#[tokio::test]
async fn me_hides_listeners_without_trigger_capability() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(FakeClock::new(1_766_700_000_000));
    let mut store = ShelfStore::open(
        &StoreConfig::new(dir.path().to_path_buf()),
        DeviceId::new("box"),
    )
    .unwrap();
    let tok_trigger = store
        .create_inbox_token("With Trigger", InboxTokenScope::ReadWrite, clock.as_ref())
        .unwrap();
    let tok_ro = store
        .create_inbox_token("Read Only", InboxTokenScope::ReadOnly, clock.as_ref())
        .unwrap();
    store
        .register_trigger_listener(
            None,
            "Claude Desktop",
            &["ask_agent".to_owned()],
            300,
            Some(9999),
            clock.as_ref(),
        )
        .unwrap();

    let (addr, tx, handle) = spawn_test_server(dir.path(), Arc::clone(&clock)).await;

    let (st, _, body) =
        http_call(addr, "GET", "/me", Some(&tok_trigger.token), None, &[], b"").await;
    assert_eq!(st, 200);
    let with_trig: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        with_trig["trigger_listeners"],
        json!([{ "name": "Claude Desktop", "actions": ["ask_agent"] }])
    );
    // Privacy check: no pid, host, or listener_id leaked.
    let entry = with_trig["trigger_listeners"][0].as_object().unwrap();
    assert!(!entry.contains_key("pid"));
    assert!(!entry.contains_key("host"));
    assert!(!entry.contains_key("listener_id"));

    let (st, _, body) = http_call(addr, "GET", "/me", Some(&tok_ro.token), None, &[], b"").await;
    assert_eq!(st, 200);
    let without_trig: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(without_trig["trigger_listeners"], json!([]));

    tx.send_replace(true);
    handle.await.unwrap();
}

#[tokio::test]
async fn trigger_require_listener_respects_404_action_filter_and_default_recording() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(FakeClock::new(1_766_700_000_000));
    let mut store = ShelfStore::open(
        &StoreConfig::new(dir.path().to_path_buf()),
        DeviceId::new("box"),
    )
    .unwrap();
    let tok = store
        .create_inbox_token("Phone", InboxTokenScope::ReadWrite, clock.as_ref())
        .unwrap();
    let (addr, tx, handle) = spawn_test_server(dir.path(), Arc::clone(&clock)).await;

    // Seed one visible clip.
    let (st, _, clip_bytes) = http_call(
        addr,
        "POST",
        "/clip",
        Some(&tok.token),
        Some("text/plain"),
        &[],
        b"trigger target",
    )
    .await;
    assert_eq!(st, 201);
    let clip_id = serde_json::from_slice::<Value>(&clip_bytes).unwrap()["item"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let seq_before = store.latest_event_seq().unwrap();

    // Missing item returns 404 even when 0 listeners and require_listener=true.
    let missing_id = ItemId::from_unix_ms(1_766_700_000_000, [0xab; 10]).to_string();
    let (st, _, _) = http_call(
        addr,
        "POST",
        "/trigger",
        Some(&tok.token),
        Some("application/json"),
        &[],
        json!({ "action": "ask_agent", "item_id": missing_id, "require_listener": true })
            .to_string()
            .as_bytes(),
    )
    .await;
    assert_eq!(st, 404);

    // 0 listeners + require_listener=true -> 200 OK, recorded: false, NO clip_events insert.
    let (st, _, bytes) = http_call(
        addr,
        "POST",
        "/trigger",
        Some(&tok.token),
        Some("application/json"),
        &[],
        json!({ "action": "ask_agent", "item_id": clip_id, "require_listener": true })
            .to_string()
            .as_bytes(),
    )
    .await;
    assert_eq!(st, 200);
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["recorded"], false);
    assert_eq!(body["listener_notified"], false);
    assert_eq!(body["active_listener_count"], 0);
    assert_eq!(store.latest_event_seq().unwrap(), seq_before);

    // Register a listener ONLY for "translate": "ask_agent" must still see 0 matching listeners.
    store
        .register_trigger_listener(
            None,
            "Translator",
            &["translate".to_owned()],
            300,
            None,
            clock.as_ref(),
        )
        .unwrap();
    let (st, _, bytes) = http_call(
        addr,
        "POST",
        "/trigger",
        Some(&tok.token),
        Some("application/json"),
        &[],
        json!({ "action": "ask_agent", "item_id": clip_id, "require_listener": true })
            .to_string()
            .as_bytes(),
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap()["recorded"],
        false
    );
    assert_eq!(store.latest_event_seq().unwrap(), seq_before);

    // Matching action "translate" succeeds with 201 and active_listeners populated.
    let (st, _, bytes) = http_call(
        addr,
        "POST",
        "/trigger",
        Some(&tok.token),
        Some("application/json"),
        &[],
        json!({ "action": "translate", "item_id": clip_id, "require_listener": true })
            .to_string()
            .as_bytes(),
    )
    .await;
    assert_eq!(st, 201);
    let ok_body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(ok_body["recorded"], true);
    assert_eq!(ok_body["listener_notified"], false);
    assert_eq!(ok_body["desktop_notified"], false);
    assert_eq!(ok_body["active_listener_count"], 1);
    assert_eq!(ok_body["active_listeners"][0]["name"], "Translator");
    let seq_after_match = store.latest_event_seq().unwrap();
    assert!(seq_after_match > seq_before);

    // Default require_listener=false records even when no matching listener is active.
    let (st, _, bytes) = http_call(
        addr,
        "POST",
        "/trigger",
        Some(&tok.token),
        Some("application/json"),
        &[],
        json!({ "action": "ask_agent", "item_id": clip_id })
            .to_string()
            .as_bytes(),
    )
    .await;
    assert_eq!(st, 201);
    let default_body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(default_body["recorded"], true);
    assert_eq!(default_body["listener_notified"], false);
    assert_eq!(default_body["active_listener_count"], 0);
    assert!(store.latest_event_seq().unwrap() > seq_after_match);

    tx.send_replace(true);
    handle.await.unwrap();
}

#[tokio::test]
async fn post_trigger_request_id_deduplicates_conflicts_and_validates_strictly() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(FakeClock::new(1_766_700_000_000));
    let mut store = ShelfStore::open(
        &StoreConfig::new(dir.path().to_path_buf()),
        DeviceId::new("box"),
    )
    .unwrap();
    let tok = store
        .create_inbox_token("Idem Phone", InboxTokenScope::ReadWrite, clock.as_ref())
        .unwrap();
    let (addr, tx, handle) = spawn_test_server(dir.path(), Arc::clone(&clock)).await;

    // Seed a clip via POST /clip.
    let (st, _, clip_bytes) = http_call(
        addr,
        "POST",
        "/clip",
        Some(&tok.token),
        Some("text/plain"),
        &[],
        b"trigger idempotency clip",
    )
    .await;
    assert_eq!(st, 201);
    let clip_id = serde_json::from_slice::<Value>(&clip_bytes).unwrap()["item"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Open an SSE stream BEFORE triggering to prove retries emit zero duplicate wake frames.
    let baseline_seq = store.latest_event_seq().unwrap();
    let (st, _, mut sse_stream, mut sse_buf) =
        open_sse(addr, "/events", &tok.token, Some(&baseline_seq.to_string())).await;
    assert_eq!(st, 200);

    // Invalid request_id values return 400 (empty, whitespace, control, oversized, bad chars).
    // Advance the fake clock between calls to stay inside the per-token /trigger rate limit.
    let oversized = "a".repeat(129);
    for bad in ["", "   ", "req 1", "req/1", oversized.as_str()] {
        clock.advance(10_000);
        let (st, _, _) = http_call(
            addr,
            "POST",
            "/trigger",
            Some(&tok.token),
            Some("application/json"),
            &[],
            json!({ "action": "ask_agent", "item_id": clip_id, "request_id": bad })
                .to_string()
                .as_bytes(),
        )
        .await;
        assert_eq!(st, 400, "expected 400 for body request_id={bad:?}");
    }
    for bad_hdr in ["", "   ", "req 1", "req/1", oversized.as_str()] {
        clock.advance(10_000);
        let (st, _, _) = http_call(
            addr,
            "POST",
            "/trigger",
            Some(&tok.token),
            Some("application/json"),
            &[("Idempotency-Key", bad_hdr)],
            json!({ "action": "ask_agent", "item_id": clip_id })
                .to_string()
                .as_bytes(),
        )
        .await;
        assert_eq!(st, 400, "expected 400 for Idempotency-Key={bad_hdr:?}");
    }

    // Mismatched body request_id vs Idempotency-Key header -> 400.
    clock.advance(10_000);
    let (st, _, _) = http_call(
        addr,
        "POST",
        "/trigger",
        Some(&tok.token),
        Some("application/json"),
        &[("Idempotency-Key", "hdr-key")],
        json!({ "action": "ask_agent", "item_id": clip_id, "request_id": "body-key" })
            .to_string()
            .as_bytes(),
    )
    .await;
    assert_eq!(st, 400);

    // First call with request_id succeeds with 201 Created.
    clock.advance(10_000);
    let (st, _, bytes1) = http_call(
        addr,
        "POST",
        "/trigger",
        Some(&tok.token),
        Some("application/json"),
        &[("Idempotency-Key", "req-abc-123")],
        json!({
            "action": "ask_agent",
            "item_id": clip_id,
            "detail": "summarise carefully",
            "request_id": "req-abc-123"
        })
        .to_string()
        .as_bytes(),
    )
    .await;
    assert_eq!(st, 201);
    let body1: Value = serde_json::from_slice(&bytes1).unwrap();
    let orig_seq = body1["seq"].as_i64().unwrap();
    let orig_event_id = body1["event_id"].as_str().unwrap().to_owned();
    assert_eq!(body1["recorded"], true);
    assert_eq!(body1["deduplicated"], false);
    assert_eq!(body1["request_id"], "req-abc-123");

    // Retry #1 (body only) and Retry #2 (header only) both return 200 deduplicated with same IDs.
    clock.advance(1_000);
    let (st, _, bytes2) = http_call(
        addr,
        "POST",
        "/trigger",
        Some(&tok.token),
        Some("application/json"),
        &[],
        json!({
            "action": "ask_agent",
            "item_id": clip_id,
            "detail": "summarise carefully",
            "request_id": "req-abc-123"
        })
        .to_string()
        .as_bytes(),
    )
    .await;
    assert_eq!(st, 200);
    let body2: Value = serde_json::from_slice(&bytes2).unwrap();
    assert_eq!(body2["recorded"], true);
    assert_eq!(body2["deduplicated"], true);
    assert_eq!(body2["seq"], orig_seq);
    assert_eq!(body2["event_id"], orig_event_id);
    assert_eq!(body2["request_id"], "req-abc-123");
    assert_eq!(body2["listener_notified"], false);
    assert_eq!(body2["desktop_notified"], false);

    clock.advance(1_000);
    let (st, _, bytes3) = http_call(
        addr,
        "POST",
        "/trigger",
        Some(&tok.token),
        Some("application/json"),
        &[("Idempotency-Key", "req-abc-123")],
        json!({
            "action": "ask_agent",
            "item_id": clip_id,
            "detail": "summarise carefully"
        })
        .to_string()
        .as_bytes(),
    )
    .await;
    assert_eq!(st, 200);
    let body3: Value = serde_json::from_slice(&bytes3).unwrap();
    assert_eq!(body3["deduplicated"], true);
    assert_eq!(body3["seq"], orig_seq);
    assert_eq!(body3["event_id"], orig_event_id);

    // Same request_id with a different action/item/detail -> 409 Conflict.
    clock.advance(10_000);
    let (st, _, conflict_bytes) = http_call(
        addr,
        "POST",
        "/trigger",
        Some(&tok.token),
        Some("application/json"),
        &[("Idempotency-Key", "req-abc-123")],
        json!({
            "action": "translate",
            "item_id": clip_id,
            "detail": "summarise carefully"
        })
        .to_string()
        .as_bytes(),
    )
    .await;
    assert_eq!(st, 409);
    assert_eq!(
        serde_json::from_slice::<Value>(&conflict_bytes).unwrap()["error"],
        "request_id_conflict"
    );

    // Only one trigger row exists for req-abc-123.
    let triggers_after_retries = store
        .events_after(baseline_seq, 20)
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == "trigger")
        .count();
    assert_eq!(triggers_after_retries, 1);

    // Two distinct request_ids on identical clip/action record TWO distinct events.
    let (st, _, bytes4) = http_call(
        addr,
        "POST",
        "/trigger",
        Some(&tok.token),
        Some("application/json"),
        &[("Idempotency-Key", "req-abc-456")],
        json!({
            "action": "ask_agent",
            "item_id": clip_id,
            "detail": "summarise carefully"
        })
        .to_string()
        .as_bytes(),
    )
    .await;
    assert_eq!(st, 201);
    let body4: Value = serde_json::from_slice(&bytes4).unwrap();
    let seq4 = body4["seq"].as_i64().unwrap();
    assert_ne!(seq4, orig_seq);
    assert_ne!(body4["event_id"].as_str().unwrap(), orig_event_id);

    // Verify SSE received exactly 2 trigger frames (one for req-abc-123, one for req-abc-456).
    let sse_raw = read_sse_until(
        &mut sse_stream,
        &mut sse_buf,
        &format!("id: {seq4}"),
        Duration::from_secs(3),
    )
    .await;
    drop(sse_stream);
    let sse_trigger_ids: Vec<i64> = parse_sse_frames(&sse_raw)
        .into_iter()
        .filter(|f| f["event"] == "trigger")
        .map(|f| f["id"].as_str().unwrap().parse::<i64>().unwrap())
        .collect();
    assert_eq!(sse_trigger_ids, vec![orig_seq, seq4]);

    tx.send_replace(true);
    handle.await.unwrap();
}

#[tokio::test]
async fn staged_agent_offers_project_in_reply_to_and_auto_copy_eligible_false() {
    use shelf_protocol::{ActorAttestation, ActorKind, ActorMeta, ClipProvenance};
    use shelf_store::{IngestMeta, IngestOptions, IngestSourceApp, RawRepresentation};

    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(FakeClock::new(1_766_700_000_000));
    let mut store = ShelfStore::open(
        &StoreConfig::new(dir.path().to_path_buf()),
        DeviceId::new("box"),
    )
    .unwrap();
    let tok = store
        .create_inbox_token("Offer Phone", InboxTokenScope::ReadWrite, clock.as_ref())
        .unwrap();

    let human_source = IngestSourceApp {
        bundle_id: "com.apple.Notes".to_owned(),
        name: "Notes".to_owned(),
        accent_argb: None,
        icon_png: None,
    };
    let human_opts = IngestOptions::default();
    let human_meta = IngestMeta {
        options: &human_opts,
        actor: Some(&ActorMeta {
            kind: ActorKind::Human,
            attestation: ActorAttestation::Observed,
            name: Some("Notes".to_owned()),
            bundle_id: Some("com.apple.Notes".to_owned()),
        }),
        provenance: None,
    };
    let human_id = match shelf_store::ingest_clipboard_items_with_provenance(
        &mut store,
        &[vec![RawRepresentation {
            uti: "public.utf8-plain-text".to_owned(),
            bytes: b"human copied prompt".to_vec(),
        }]],
        Some(&human_source),
        &shelf_core::PrivacyPolicy::default(),
        &DeviceId::new("box"),
        clock.as_ref(),
        &human_meta,
    )
    .unwrap()
    {
        shelf_store::IngestOutcome::Stored { item, .. } => item.id,
        other => panic!("expected Stored human item, got {other:?}"),
    };

    clock.advance(1_000);
    let agent_source = IngestSourceApp {
        bundle_id: "agent.codex".to_owned(),
        name: "Agent · codex".to_owned(),
        accent_argb: None,
        icon_png: None,
    };
    let agent_prov = ClipProvenance {
        in_reply_to: Some(human_id),
        ..ClipProvenance::default()
    };
    let agent_opts = IngestOptions::default();
    let agent_meta = IngestMeta {
        options: &agent_opts,
        actor: Some(&ActorMeta {
            kind: ActorKind::Agent,
            attestation: ActorAttestation::SelfDeclared,
            name: Some("codex".to_owned()),
            bundle_id: Some("agent.codex".to_owned()),
        }),
        provenance: Some(&agent_prov),
    };
    let offer_id = match shelf_store::ingest_clipboard_items_with_provenance(
        &mut store,
        &[vec![RawRepresentation {
            uti: "public.utf8-plain-text".to_owned(),
            bytes: b"staged agent reply text".to_vec(),
        }]],
        Some(&agent_source),
        &shelf_core::PrivacyPolicy::default(),
        &DeviceId::new("box"),
        clock.as_ref(),
        &agent_meta,
    )
    .unwrap()
    {
        shelf_store::IngestOutcome::Stored { item, .. } => item.id,
        other => panic!("expected Stored agent offer, got {other:?}"),
    };

    let (addr, tx, handle) = spawn_test_server(dir.path(), Arc::clone(&clock)).await;

    // GET /now returns the newest clip (the staged agent offer).
    let (st, _, now_bytes) = http_call(addr, "GET", "/now", Some(&tok.token), None, &[], b"").await;
    assert_eq!(st, 200);
    let now_val: Value = serde_json::from_slice(&now_bytes).unwrap();
    assert_eq!(now_val["item"]["id"], offer_id.to_string());
    assert_eq!(now_val["item"]["auto_copy_eligible"], false);
    assert_eq!(now_val["item"]["in_reply_to"], human_id.to_string());

    // GET /item/:offer_id exposes the same fields.
    let (st, _, offer_bytes) = http_call(
        addr,
        "GET",
        &format!("/item/{offer_id}"),
        Some(&tok.token),
        None,
        &[],
        b"",
    )
    .await;
    assert_eq!(st, 200);
    let offer_val: Value = serde_json::from_slice(&offer_bytes).unwrap();
    assert_eq!(offer_val["auto_copy_eligible"], false);
    assert_eq!(offer_val["in_reply_to"], human_id.to_string());

    // Normal human copy keeps auto_copy_eligible omitted (backwards-compatible default true).
    let (st, _, human_bytes) = http_call(
        addr,
        "GET",
        &format!("/item/{human_id}"),
        Some(&tok.token),
        None,
        &[],
        b"",
    )
    .await;
    assert_eq!(st, 200);
    let human_val: Value = serde_json::from_slice(&human_bytes).unwrap();
    assert!(human_val.get("auto_copy_eligible").is_none());
    assert!(human_val.get("in_reply_to").is_none());

    tx.send_replace(true);
    handle.await.unwrap();
}

#[tokio::test]
async fn deduplicated_identical_text_reflects_latest_occurrence_for_auto_copy_eligibility() {
    use shelf_protocol::{ActorAttestation, ActorKind, ActorMeta, ClipProvenance};
    use shelf_store::{IngestMeta, IngestOptions, IngestSourceApp, RawRepresentation};

    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(FakeClock::new(1_766_700_000_000));
    let mut store = ShelfStore::open(
        &StoreConfig::new(dir.path().to_path_buf()),
        DeviceId::new("box"),
    )
    .unwrap();
    let tok = store
        .create_inbox_token("Dedup Phone", InboxTokenScope::ReadWrite, clock.as_ref())
        .unwrap();

    let (addr, tx, handle) = spawn_test_server(dir.path(), Arc::clone(&clock)).await;

    let human_source = IngestSourceApp {
        bundle_id: "com.apple.Notes".to_owned(),
        name: "Notes".to_owned(),
        accent_argb: None,
        icon_png: None,
    };
    let agent_source = IngestSourceApp {
        bundle_id: "agent.codex".to_owned(),
        name: "Agent · codex".to_owned(),
        accent_argb: None,
        icon_png: None,
    };
    let opts = IngestOptions::default();

    // Seed a parent clip to use as in_reply_to.
    let parent_id = match shelf_store::ingest_clipboard_items_with_provenance(
        &mut store,
        &[vec![RawRepresentation {
            uti: "public.utf8-plain-text".to_owned(),
            bytes: b"parent prompt".to_vec(),
        }]],
        Some(&human_source),
        &shelf_core::PrivacyPolicy::default(),
        &DeviceId::new("box"),
        clock.as_ref(),
        &IngestMeta {
            options: &opts,
            actor: Some(&ActorMeta {
                kind: ActorKind::Human,
                attestation: ActorAttestation::Observed,
                name: Some("Notes".to_owned()),
                bundle_id: Some("com.apple.Notes".to_owned()),
            }),
            provenance: None,
        },
    )
    .unwrap()
    {
        shelf_store::IngestOutcome::Stored { item, .. } => item.id,
        other => panic!("expected Stored parent, got {other:?}"),
    };

    // Case 1: human -> agent identical-text deduplication.
    clock.advance(1_000);
    let h_id = match shelf_store::ingest_clipboard_items_with_provenance(
        &mut store,
        &[vec![RawRepresentation {
            uti: "public.utf8-plain-text".to_owned(),
            bytes: b"shared identical reply".to_vec(),
        }]],
        Some(&human_source),
        &shelf_core::PrivacyPolicy::default(),
        &DeviceId::new("box"),
        clock.as_ref(),
        &IngestMeta {
            options: &opts,
            actor: Some(&ActorMeta {
                kind: ActorKind::Human,
                attestation: ActorAttestation::Observed,
                name: Some("Notes".to_owned()),
                bundle_id: Some("com.apple.Notes".to_owned()),
            }),
            provenance: None,
        },
    )
    .unwrap()
    {
        shelf_store::IngestOutcome::Stored {
            item,
            deduplicated: false,
            ..
        } => item.id,
        other => panic!("expected new human clip, got {other:?}"),
    };

    clock.advance(1_000);
    let reply_prov = ClipProvenance {
        in_reply_to: Some(parent_id),
        ..ClipProvenance::default()
    };
    let a_id = match shelf_store::ingest_clipboard_items_with_provenance(
        &mut store,
        &[vec![RawRepresentation {
            uti: "public.utf8-plain-text".to_owned(),
            bytes: b"shared identical reply".to_vec(),
        }]],
        Some(&agent_source),
        &shelf_core::PrivacyPolicy::default(),
        &DeviceId::new("box"),
        clock.as_ref(),
        &IngestMeta {
            options: &opts,
            actor: Some(&ActorMeta {
                kind: ActorKind::Agent,
                attestation: ActorAttestation::SelfDeclared,
                name: Some("codex".to_owned()),
                bundle_id: Some("agent.codex".to_owned()),
            }),
            provenance: Some(&reply_prov),
        },
    )
    .unwrap()
    {
        shelf_store::IngestOutcome::Stored {
            item,
            deduplicated: true,
            ..
        } => item.id,
        other => panic!("expected deduplicated agent reply, got {other:?}"),
    };
    assert_eq!(h_id, a_id);

    let (st, _, bytes) = http_call(
        addr,
        "GET",
        &format!("/item/{a_id}"),
        Some(&tok.token),
        None,
        &[],
        b"",
    )
    .await;
    assert_eq!(st, 200);
    let view: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        view["auto_copy_eligible"], false,
        "human -> agent dedup must project auto_copy_eligible=false"
    );
    assert_eq!(
        view["in_reply_to"],
        parent_id.to_string(),
        "human -> agent dedup must expose latest occurrence's in_reply_to"
    );

    // Case 2: agent -> human identical-text deduplication (both explicit and actor=None OS copy).
    clock.advance(1_000);
    let agent_first_id = match shelf_store::ingest_clipboard_items_with_provenance(
        &mut store,
        &[vec![RawRepresentation {
            uti: "public.utf8-plain-text".to_owned(),
            bytes: b"agent first then human".to_vec(),
        }]],
        Some(&agent_source),
        &shelf_core::PrivacyPolicy::default(),
        &DeviceId::new("box"),
        clock.as_ref(),
        &IngestMeta {
            options: &opts,
            actor: Some(&ActorMeta {
                kind: ActorKind::Agent,
                attestation: ActorAttestation::SelfDeclared,
                name: Some("codex".to_owned()),
                bundle_id: Some("agent.codex".to_owned()),
            }),
            provenance: Some(&reply_prov),
        },
    )
    .unwrap()
    {
        shelf_store::IngestOutcome::Stored {
            item,
            deduplicated: false,
            ..
        } => item.id,
        other => panic!("expected new agent offer, got {other:?}"),
    };

    // Desktop human copy passes actor=None and source_app=Notes.
    clock.advance(1_000);
    let human_after_id = match shelf_store::ingest_clipboard_items_with_provenance(
        &mut store,
        &[vec![RawRepresentation {
            uti: "public.utf8-plain-text".to_owned(),
            bytes: b"agent first then human".to_vec(),
        }]],
        Some(&human_source),
        &shelf_core::PrivacyPolicy::default(),
        &DeviceId::new("box"),
        clock.as_ref(),
        &IngestMeta {
            options: &opts,
            actor: None,
            provenance: None,
        },
    )
    .unwrap()
    {
        shelf_store::IngestOutcome::Stored {
            item,
            deduplicated: true,
            ..
        } => item.id,
        other => panic!("expected deduplicated human copy, got {other:?}"),
    };
    assert_eq!(agent_first_id, human_after_id);

    let (st, _, bytes) = http_call(
        addr,
        "GET",
        &format!("/item/{human_after_id}"),
        Some(&tok.token),
        None,
        &[],
        b"",
    )
    .await;
    assert_eq!(st, 200);
    let view: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(
        view.get("auto_copy_eligible").is_none(),
        "agent -> human dedup should revert to auto_copy_eligible=true (omitted), got {view}"
    );
    assert!(
        view.get("in_reply_to").is_none(),
        "agent -> human dedup should clear in_reply_to, got {view}"
    );

    tx.send_replace(true);
    handle.await.unwrap();
}
