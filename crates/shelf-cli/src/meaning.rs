//! CLI-only client for local semantic embedding queries over `sense.sock`.
//!
//! Keeps `shelf-cli` free of ML crates by speaking the newline-delimited JSON protocol exposed by
//! `shelf-sense serve` (`{"op":"embed_query","query":"..."}\n`). Exact search results are never
//! discarded when vectors are missing, `sense.sock` is unavailable, or model versions differ.

use std::collections::HashSet;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use shelf_core::{Page, ParsedQuery, QueryTerm, SourceFilter};
use shelf_protocol::{ActorKind, ClipItem, ItemId, ItemPresence};
use shelf_store::{VectorIndex, item_matches_query};

use crate::commands::{Reply, line};
use crate::ops::{CmdError, ItemSummary, ShelfOps};

/// Default Unix domain socket filename inside Shelf's data directory.
pub const SENSE_SOCKET_FILENAME: &str = "sense.sock";
/// Env var override letting tests or callers point `shelf find --meaning` at a custom socket.
pub const SENSE_SOCKET_ENV: &str = "SHELF_SENSE_SOCK";
/// Per-request read/write timeout for `sense.sock`.
const SENSE_IO_TIMEOUT: Duration = Duration::from_secs(5);
/// Hard cap on a single JSON-line reply read from `sense.sock`.
const MAX_SENSE_RESPONSE_BYTES: u64 = 1024 * 1024;
/// Bounded wait for a freshly spawned `shelf-sense serve` to bind `sense.sock`.
const SENSE_SPAWN_RETRY_BUDGET: Duration = Duration::from_secs(3);
/// Short backoff between connect retries while waiting for `sense.sock`.
const SENSE_SPAWN_RETRY_INTERVAL: Duration = Duration::from_millis(100);
/// Idle-exit timeout passed when auto-spawning `shelf-sense serve`.
const SENSE_AUTO_IDLE_EXIT_SECS: &str = "30";

/// JSON request payload sent to `sense.sock`.
#[derive(Debug, Serialize)]
struct SenseQueryRequest<'a> {
    op: &'static str,
    query: &'a str,
}

/// JSON response payload returned by `sense.sock`.
#[derive(Debug, Deserialize)]
struct SenseQueryResponse {
    ok: bool,
    #[serde(default)]
    model_name: Option<String>,
    #[serde(default)]
    model_version: Option<String>,
    #[serde(default)]
    vec: Option<Vec<f32>>,
    #[serde(default)]
    error: Option<String>,
}

/// Status string recorded in `--json` under `meaning_status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MeaningStatus {
    Ok,
    NoVectorsIndexed,
    SenseUnavailable,
    ModelMismatch,
}

/// One hydrated semantic match with its cosine similarity score.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MeaningHit {
    #[serde(flatten)]
    pub item: ItemSummary,
    pub score: f32,
}

/// Outcome of the optional `--meaning` pass appended after exact `shelf find`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MeaningOutcome {
    pub status: MeaningStatus,
    pub items: Vec<MeaningHit>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl MeaningOutcome {
    fn degraded(status: MeaningStatus, note: impl Into<String>) -> Self {
        Self {
            status,
            items: Vec::new(),
            note: Some(note.into()),
        }
    }
}

/// Resolves the `sense.sock` path and whether it came from `SHELF_SENSE_SOCK`.
#[must_use]
pub fn resolve_sense_socket(data_dir: &Path) -> (PathBuf, bool) {
    if let Some(raw) = std::env::var_os(SENSE_SOCKET_ENV)
        && !raw.is_empty()
    {
        return (PathBuf::from(raw), true);
    }
    (data_dir.join(SENSE_SOCKET_FILENAME), false)
}

fn should_auto_spawn(is_override: bool) -> bool {
    if is_override {
        return false;
    }
    if std::env::var("SHELF_FAKE_PLATFORM")
        .ok()
        .is_some_and(|v| v.trim() == "1")
    {
        return false;
    }
    if std::env::args_os().any(|a| a == "--fake-platform") {
        return false;
    }
    true
}

fn find_shelf_sense_binary() -> Option<PathBuf> {
    if let Some(exe_dir) = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .ok()
        .and_then(|p| p.parent().map(Path::to_owned))
    {
        let sibling = exe_dir.join("shelf-sense");
        if sibling.is_file() {
            return Some(sibling);
        }
    }
    if let Some(home) = std::env::home_dir() {
        let local_bin = home.join(".local").join("bin").join("shelf-sense");
        if local_bin.is_file() {
            return Some(local_bin);
        }
    }
    None
}

/// Returns the free-text portion of `query` with inline filter tokens and exclusions removed.
#[must_use]
pub fn free_text_query(query: &ParsedQuery) -> String {
    query
        .terms
        .iter()
        .filter_map(|term| match term {
            QueryTerm::Token(s) | QueryTerm::Phrase(s) => {
                let trimmed = s.trim();
                (!trimmed.is_empty()).then_some(trimmed)
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(process): detached shelf-sense serve --idle-exit 30 launched on explicit --meaning query"
)]
fn spawn_sense_server(data_dir: &Path) -> Result<(PathBuf, Child), String> {
    let bin = find_shelf_sense_binary().ok_or_else(|| {
        "sense.sock is not running and shelf-sense binary was not found".to_owned()
    })?;
    let mut cmd = Command::new(&bin);
    cmd.arg("serve")
        .arg("--data-dir")
        .arg(data_dir)
        .arg("--idle-exit")
        .arg(SENSE_AUTO_IDLE_EXIT_SECS)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // Run in its own process group so Ctrl-C on a single CLI query does not tear down the
        // shared daemon mid-request; `--idle-exit 30` handles shutdown cleanly instead.
        .process_group(0);
    let child = cmd
        .spawn()
        .map_err(|err| format!("failed to spawn {}: {err}", bin.display()))?;
    Ok((bin, child))
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(time): bounded 3s retry deadline while spawned shelf-sense binds sense.sock"
)]
fn connect_sense_socket(
    socket_path: &Path,
    data_dir: &Path,
    allow_spawn: bool,
) -> Result<UnixStream, String> {
    let first_err = match UnixStream::connect(socket_path) {
        Ok(stream) => return Ok(stream),
        Err(err) => err,
    };
    let should_retry = allow_spawn
        && matches!(
            first_err.kind(),
            ErrorKind::NotFound | ErrorKind::ConnectionRefused
        );
    if !should_retry {
        return Err(format!(
            "could not connect to {}: {first_err}",
            socket_path.display()
        ));
    }
    let (bin, mut child) = spawn_sense_server(data_dir)?;
    let deadline = Instant::now() + SENSE_SPAWN_RETRY_BUDGET;
    let mut last_err = first_err;
    while Instant::now() < deadline {
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!(
                "{} exited before binding {} ({status})",
                bin.display(),
                socket_path.display()
            ));
        }
        std::thread::park_timeout(SENSE_SPAWN_RETRY_INTERVAL);
        match UnixStream::connect(socket_path) {
            // Short-lived CLI intentionally hands ownership off to the detached
            // `shelf-sense serve --idle-exit 30` daemon; all stdio handles are null so PID 1 /
            // launchd reaps it cleanly once it idles out.
            Ok(stream) => return Ok(stream),
            Err(err) => last_err = err,
        }
    }
    // Reap immediately if the daemon already died; leave a slow cold starter running so it can
    // finish loading and self-exit via `--idle-exit 30`.
    if let Ok(Some(status)) = child.try_wait() {
        return Err(format!(
            "{} exited before binding {} ({status})",
            bin.display(),
            socket_path.display()
        ));
    }
    Err(format!(
        "timed out waiting for {} after starting shelf-sense: {last_err}",
        socket_path.display()
    ))
}

fn request_query_embedding(
    socket_path: &Path,
    data_dir: &Path,
    query: &str,
    allow_spawn: bool,
) -> Result<SenseQueryResponse, String> {
    let mut stream = connect_sense_socket(socket_path, data_dir, allow_spawn)?;
    stream
        .set_read_timeout(Some(SENSE_IO_TIMEOUT))
        .map_err(|e| format!("failed to set sense.sock read timeout: {e}"))?;
    stream
        .set_write_timeout(Some(SENSE_IO_TIMEOUT))
        .map_err(|e| format!("failed to set sense.sock write timeout: {e}"))?;

    let mut payload = serde_json::to_vec(&SenseQueryRequest {
        op: "embed_query",
        query,
    })
    .map_err(|e| format!("failed to encode sense request: {e}"))?;
    payload.push(b'\n');
    stream
        .write_all(&payload)
        .map_err(|e| format!("failed to write to sense.sock: {e}"))?;
    stream
        .flush()
        .map_err(|e| format!("failed to flush sense.sock: {e}"))?;
    drop(stream.shutdown(Shutdown::Write));

    let mut buf = Vec::new();
    let reader = BufReader::new(stream);
    reader
        .take(MAX_SENSE_RESPONSE_BYTES + 1)
        .read_until(b'\n', &mut buf)
        .map_err(|e| format!("failed to read from sense.sock: {e}"))?;
    if buf.len() as u64 > MAX_SENSE_RESPONSE_BYTES {
        return Err("sense.sock response exceeded 1 MiB limit".to_owned());
    }
    if buf.is_empty() {
        return Err("sense.sock closed connection without replying".to_owned());
    }
    serde_json::from_slice::<SenseQueryResponse>(&buf)
        .map_err(|e| format!("invalid JSON response from sense.sock: {e}"))
}

fn item_matches_meaning_query(
    ops: &ShelfOps<'_>,
    item: &ClipItem,
    query: &ParsedQuery,
    base_query: &ParsedQuery,
    peer_endpoints_for_device: Option<&HashSet<String>>,
    need_provenance: bool,
) -> Result<bool, CmdError> {
    if !item_matches_query(item, base_query) {
        return Ok(false);
    }
    if query.away_only && !matches!(ops.store.item_presence(item), ItemPresence::Remote { .. }) {
        return Ok(false);
    }
    if let Some(device) = &query.device {
        let needle = device.to_lowercase();
        let direct_match = item.origin_device.as_str().to_lowercase().contains(&needle);
        let peer_match =
            peer_endpoints_for_device.is_some_and(|set| set.contains(item.origin_device.as_str()));
        if !direct_match && !peer_match {
            return Ok(false);
        }
    }
    if !need_provenance {
        if query.sources.any() {
            let matched_web =
                query.sources.web && item.source_url.as_deref().and_then(Page::parse).is_some();
            if !matched_web {
                return Ok(false);
            }
        }
        return Ok(true);
    }

    let provs = ops.store.get_item_provenances(&[item.id])?;
    let (actor, _, received) = provs
        .get(&item.id)
        .map(|(a, p, r)| (a.as_ref(), p.as_ref(), *r))
        .unwrap_or((None, None, false));
    let has_agent_bundle = item.source_app.as_ref().is_some_and(|a| {
        a.bundle_id
            .get(..6)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("agent."))
    });
    let is_agent = actor.is_some_and(|a| a.kind == ActorKind::Agent) || has_agent_bundle;
    if query.human_only && is_agent {
        return Ok(false);
    }
    if query.agent_only && !is_agent {
        return Ok(false);
    }
    if query.sources.any() {
        let matched_web =
            query.sources.web && item.source_url.as_deref().and_then(Page::parse).is_some();
        let matched_agent = query.sources.agent && is_agent;
        let matched_other =
            query.sources.other_device && (received || item.origin_device != ops.device_id);
        if !(matched_web || matched_agent || matched_other) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Runs the local vector search for the free-text terms of `query` using the resolved `sense.sock`
/// path (or `SHELF_SENSE_SOCK` override) and optional detached auto-spawn, while enforcing all
/// active `ParsedQuery` filters and `AgentPolicy`.
pub fn search_meaning(
    ops: &ShelfOps<'_>,
    query: &ParsedQuery,
    limit: usize,
    min_score: f32,
    exact_ids: &HashSet<ItemId>,
) -> Result<MeaningOutcome, CmdError> {
    let (socket_path, is_override) = resolve_sense_socket(&ops.data_dir);
    let allow_spawn = should_auto_spawn(is_override);
    search_meaning_at(
        ops,
        query,
        limit,
        min_score,
        exact_ids,
        &socket_path,
        allow_spawn,
    )
}

/// Runs semantic search against an explicit `socket_path` (used by unit tests without mutating
/// process-wide environment variables).
pub fn search_meaning_at(
    ops: &ShelfOps<'_>,
    query: &ParsedQuery,
    limit: usize,
    min_score: f32,
    exact_ids: &HashSet<ItemId>,
    socket_path: &Path,
    allow_spawn: bool,
) -> Result<MeaningOutcome, CmdError> {
    let embed_text = free_text_query(query);
    if embed_text.is_empty() {
        return Ok(MeaningOutcome {
            status: MeaningStatus::Ok,
            items: Vec::new(),
            note: None,
        });
    }

    let Some(index) = VectorIndex::load_active(ops.store, None, None)? else {
        return Ok(MeaningOutcome::degraded(
            MeaningStatus::NoVectorsIndexed,
            "No vectors indexed yet; run 'shelf-sense embed' first.",
        ));
    };

    let resp = match request_query_embedding(socket_path, &ops.data_dir, &embed_text, allow_spawn) {
        Ok(resp) => resp,
        Err(reason) => {
            return Ok(MeaningOutcome::degraded(
                MeaningStatus::SenseUnavailable,
                format!("meaning search unavailable ({reason}); run 'shelf-sense serve' first."),
            ));
        }
    };
    if !resp.ok {
        let err = resp
            .error
            .unwrap_or_else(|| "sense.sock returned an error".to_owned());
        return Ok(MeaningOutcome::degraded(
            MeaningStatus::SenseUnavailable,
            format!("meaning search unavailable ({err}); run 'shelf-sense serve' first."),
        ));
    }

    let got_name = resp.model_name.as_deref();
    let got_version = resp.model_version.as_deref();
    if got_name != Some(index.model_name()) || got_version != Some(index.model_version()) {
        return Ok(MeaningOutcome::degraded(
            MeaningStatus::ModelMismatch,
            format!(
                "meaning search skipped: model mismatch (sense.sock={}:{}, index={}:{}); run 'shelf-sense embed' to re-index.",
                got_name.unwrap_or("unknown"),
                got_version.unwrap_or("unknown"),
                index.model_name(),
                index.model_version(),
            ),
        ));
    }

    let Some(query_vec) = resp.vec else {
        return Ok(MeaningOutcome::degraded(
            MeaningStatus::SenseUnavailable,
            "meaning search unavailable (sense.sock response missing vec); run 'shelf-sense serve' first.",
        ));
    };
    if query_vec.len() < index.dim() {
        return Ok(MeaningOutcome::degraded(
            MeaningStatus::ModelMismatch,
            format!(
                "meaning search skipped: query vector dim {} is smaller than index dim {}; run 'shelf-sense embed' to re-index.",
                query_vec.len(),
                index.dim(),
            ),
        ));
    }
    if query_vec.iter().take(index.dim()).any(|v| !v.is_finite()) {
        return Ok(MeaningOutcome::degraded(
            MeaningStatus::SenseUnavailable,
            "meaning search unavailable (sense.sock returned non-finite vector).",
        ));
    }

    let policy = ops.store.load_agent_policy()?;
    let mut base_query = query.clone();
    base_query.human_only = false;
    base_query.agent_only = false;
    base_query.away_only = false;
    base_query.sources = SourceFilter::default();
    base_query.device = None;
    let need_provenance =
        query.human_only || query.agent_only || query.sources.agent || query.sources.other_device;
    let peer_endpoints_for_device: Option<HashSet<String>> = match query.device.as_deref() {
        Some(dev) => {
            let needle = dev.to_lowercase();
            Some(
                ops.store
                    .list_sync_peers(true)?
                    .into_iter()
                    .filter(|p| p.name.to_lowercase().contains(&needle))
                    .map(|p| p.endpoint_id)
                    .collect(),
            )
        }
        None => None,
    };

    // Search the full index before applying policy and query filtering so filtered-out clips
    // cannot starve lower-ranked matching hits from filling `limit`.
    let raw_hits = index.search(&query_vec, index.len(), min_score, exact_ids);
    let mut items = Vec::with_capacity(limit.min(raw_hits.len()));
    for hit in raw_hits {
        if items.len() >= limit {
            break;
        }
        let Some(item) = ops.store.get_item(hit.item_id)? else {
            continue;
        };
        if item.deleted_at_ms.is_some() {
            continue;
        }
        let app_bundle = item.source_app.as_ref().map(|a| a.bundle_id.as_str());
        if !policy.can_read_item(item.is_local_only, app_bundle) {
            continue;
        }
        if !item_matches_meaning_query(
            ops,
            &item,
            query,
            &base_query,
            peer_endpoints_for_device.as_ref(),
            need_provenance,
        )? {
            continue;
        }
        items.push(MeaningHit {
            item: ops.summary(&item)?,
            score: hit.score,
        });
    }

    Ok(MeaningOutcome {
        status: MeaningStatus::Ok,
        items,
        note: None,
    })
}

/// Attaches `outcome` to an exact `shelf find` [`Reply`] without disturbing exact hits or exit 0.
pub fn apply_meaning_outcome(reply: &mut Reply, outcome: &MeaningOutcome, now: u64) {
    let serialized: Vec<Value> = outcome
        .items
        .iter()
        .filter_map(|hit| serde_json::to_value(hit).ok())
        .collect();
    reply.json["meaning_status"] = json!(outcome.status);
    reply.json["meaning_items"] = Value::Array(serialized);
    if let Some(note) = &outcome.note {
        reply.notes.push(note.clone());
    }
    if !outcome.items.is_empty() {
        let mut section = String::from("--- by meaning ---\n");
        for hit in &outcome.items {
            section.push_str(&format!("{:.2}\t{}", hit.score, line(&hit.item, now)));
        }
        match reply.body.as_mut() {
            Some(body) => body.push_str(&section),
            None => reply.body = Some(section),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::{Invocation, Surface, parse_cli};
    use crate::commands::run;
    use crate::ops::tests::Bench;
    use shelf_core::{AgentPolicy, PrivacyPolicy, WireErrorCode};
    use shelf_protocol::{ActorAttestation, ActorMeta, DeviceId};
    use shelf_store::{
        IngestMeta, IngestOptions, IngestSourceApp, RawRepresentation, embed_input_for_item,
        embed_text_hash, ingest_clipboard_items, ingest_clipboard_items_with_provenance,
        quantise_int8,
    };
    use std::os::unix::net::UnixListener;
    use std::thread;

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
        reason = "test owns and joins the single-request mock sense.sock listener thread"
    )]
    fn spawn_mock_sense(
        sock_path: &Path,
        model_name: &str,
        model_version: &str,
        vec: Vec<f32>,
    ) -> thread::JoinHandle<String> {
        let listener = UnixListener::bind(sock_path).unwrap();
        let model_name = model_name.to_owned();
        let model_version = model_version.to_owned();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut req_line = String::new();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            reader.read_line(&mut req_line).unwrap();
            let req: Value = serde_json::from_str(&req_line).unwrap();
            assert_eq!(req["op"], "embed_query");
            let query = req["query"].as_str().unwrap_or_default().to_owned();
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
            query
        })
    }

    fn capture_with_app(
        ops: &mut ShelfOps<'_>,
        text: &str,
        bundle_id: &str,
        app_name: &str,
    ) -> ItemId {
        let raw = vec![vec![RawRepresentation {
            uti: "public.utf8-plain-text".to_owned(),
            bytes: text.as_bytes().to_vec(),
        }]];
        let src = IngestSourceApp {
            bundle_id: bundle_id.to_owned(),
            name: app_name.to_owned(),
            accent_argb: None,
            icon_png: None,
        };
        let outcome = ingest_clipboard_items(
            ops.store,
            &raw,
            Some(&src),
            &PrivacyPolicy::default(),
            &ops.device_id,
            ops.clock,
            &IngestOptions::default(),
        )
        .unwrap();
        match outcome {
            shelf_store::IngestOutcome::Stored { item, .. } => item.id,
            other => panic!("unexpected ingest outcome: {other:?}"),
        }
    }

    fn index_item(
        ops: &mut ShelfOps<'_>,
        item_id: ItemId,
        model: &str,
        version: &str,
        vec: &[f32],
    ) {
        let item = ops.store.get_item(item_id).unwrap().unwrap();
        let search_text = ops
            .store
            .list_unindexed_vectors(model, version, vec.len() as u16, None, 50)
            .unwrap()
            .into_iter()
            .find(|p| p.item_id == item_id)
            .map(|p| p.embed_input)
            .unwrap_or_else(|| embed_input_for_item(item.title.as_deref(), &item.preview_text));
        let hash = embed_text_hash(&search_text);
        let (scale, bytes) = quantise_int8(vec, vec.len()).unwrap();
        assert!(
            ops.store
                .set_item_vector(
                    item_id,
                    &hash,
                    model,
                    version,
                    vec.len() as u16,
                    scale,
                    &bytes,
                    ops.clock.now_unix_ms(),
                )
                .unwrap()
        );
    }

    #[test]
    fn exact_plus_meaning_and_zero_exact_plus_meaning_and_policy_filter() {
        let mut bench = Bench::new();
        let mut ops = bench.ops("cli");
        let c1 = capture_with_app(
            &mut ops,
            "quarterly invoice receipt",
            "com.apple.Safari",
            "Safari",
        );
        let c2 = capture_with_app(
            &mut ops,
            "monthly billing statement",
            "com.apple.mail",
            "Mail",
        );
        let hidden = capture_with_app(
            &mut ops,
            "secret treasury ledger",
            "com.example.Secret",
            "Secret",
        );

        let dim = 64;
        // c1 matches exact query "invoice" and has axis 0.
        index_item(&mut ops, c1, "embeddinggemma-2-q4", "v1", &unit_vec(dim, 0));
        // c2 has no exact match for "invoice" but scores ~0.8 against query axis 0.
        index_item(
            &mut ops,
            c2,
            "embeddinggemma-2-q4",
            "v1",
            &blend_vec(dim, 0, 0.8, 1, 0.6),
        );
        // hidden scores higher than c2 (~0.95) but is blocked by AgentPolicy.
        index_item(
            &mut ops,
            hidden,
            "embeddinggemma-2-q4",
            "v1",
            &blend_vec(dim, 0, 0.95, 2, 0.312),
        );

        let mut policy = AgentPolicy::default();
        policy
            .blocked_bundles
            .insert("com.example.Secret".to_owned());
        ops.store.save_agent_policy(&policy).unwrap();

        let sock_dir = tempfile::tempdir().unwrap();
        let sock = sock_dir.path().join(SENSE_SOCKET_FILENAME);

        // 1. Exact hit (c1) + meaning hit (c2), hidden clip excluded cleanly.
        let srv = spawn_mock_sense(&sock, "embeddinggemma-2-q4", "v1", unit_vec(dim, 0));
        let query = ops.store.parse_query("invoice", ops.clock).unwrap();
        let exact = ops
            .search_paged(&query, 10, None, shelf_core::AgentAction::Search)
            .unwrap();
        assert_eq!(exact.items.len(), 1);
        assert_eq!(exact.items[0].id, c1.to_string());

        let exact_ids: HashSet<ItemId> = [c1].into_iter().collect();
        let outcome = search_meaning_at(&ops, &query, 1, 0.25, &exact_ids, &sock, false).unwrap();
        assert_eq!(srv.join().unwrap(), "invoice");
        assert_eq!(outcome.status, MeaningStatus::Ok);
        assert_eq!(outcome.items.len(), 1);
        assert_eq!(outcome.items[0].item.id, c2.to_string());
        assert!(outcome.items[0].score > 0.75);

        let mut reply = Reply {
            json: serde_json::to_value(&exact).unwrap(),
            text: String::new(),
            body: Some(line(&exact.items[0], ops.clock.now_unix_ms())),
            notes: Vec::new(),
            exit_code: 0,
        };
        apply_meaning_outcome(&mut reply, &outcome, ops.clock.now_unix_ms());
        assert_eq!(reply.exit_code, 0);
        assert_eq!(reply.json["meaning_status"], "ok");
        assert_eq!(reply.json["items"].as_array().unwrap().len(), 1);
        assert_eq!(reply.json["meaning_items"].as_array().unwrap().len(), 1);
        assert_eq!(reply.json["meaning_items"][0]["id"], c2.to_string());
        assert!(reply.json["meaning_items"][0]["score"].as_f64().unwrap() > 0.75);
        let body = reply.body.unwrap();
        assert!(body.contains("quarterly invoice receipt"));
        assert!(body.contains("--- by meaning ---"));
        assert!(body.contains("monthly billing statement"));
        assert!(body.contains("\t"));

        // 2. Zero exact hits + meaning hit (c2).
        let sock2 = sock_dir.path().join("sense-zero.sock");
        let srv2 = spawn_mock_sense(&sock2, "embeddinggemma-2-q4", "v1", unit_vec(dim, 0));
        let empty_query = ops.store.parse_query("zyxwvut", ops.clock).unwrap();
        let empty_exact = ops
            .search_paged(&empty_query, 10, None, shelf_core::AgentAction::Search)
            .unwrap();
        assert_eq!(empty_exact.items.len(), 0);
        let outcome2 =
            search_meaning_at(&ops, &empty_query, 5, 0.7, &HashSet::new(), &sock2, false).unwrap();
        assert_eq!(srv2.join().unwrap(), "zyxwvut");
        assert_eq!(outcome2.status, MeaningStatus::Ok);
        // c1 (~1.0) and c2 (~0.8) survive; hidden clip is filtered out.
        assert_eq!(outcome2.items.len(), 2);
        assert_eq!(outcome2.items[0].item.id, c1.to_string());
        assert_eq!(outcome2.items[1].item.id, c2.to_string());
        // Raising min_score above 0.9 keeps only c1.
        let sock3 = sock_dir.path().join("sense-strict.sock");
        let srv3 = spawn_mock_sense(&sock3, "embeddinggemma-2-q4", "v1", unit_vec(dim, 0));
        let outcome3 =
            search_meaning_at(&ops, &empty_query, 5, 0.9, &HashSet::new(), &sock3, false).unwrap();
        let _ = srv3.join().unwrap();
        assert_eq!(outcome3.items.len(), 1);
        assert_eq!(outcome3.items[0].item.id, c1.to_string());
    }

    #[test]
    fn no_vectors_indexed_returns_exit_zero_with_hint() {
        let mut bench = Bench::new();
        let mut ops = bench.ops("cli");
        let _ = capture_with_app(&mut ops, "invoice receipt", "com.apple.Safari", "Safari");

        let words: Vec<String> = ["find", "--meaning", "invoice"]
            .into_iter()
            .map(ToOwned::to_owned)
            .collect();
        let Ok(Invocation::Run { command, args, .. }) = parse_cli(&words) else {
            panic!("failed to parse find --meaning");
        };
        let reply = run(&mut ops, command, &args, Surface::Cli).unwrap();
        assert_eq!(reply.exit_code, 0);
        assert_eq!(reply.json["count"], 1);
        assert_eq!(reply.json["meaning_status"], "no_vectors_indexed");
        assert_eq!(reply.json["meaning_items"].as_array().unwrap().len(), 0);
        assert!(
            reply
                .notes
                .iter()
                .any(|n| n.contains("No vectors indexed yet") && n.contains("shelf-sense embed")),
            "unexpected notes: {:?}",
            reply.notes
        );
    }

    #[test]
    fn model_mismatch_and_unavailable_degrade_gracefully() {
        let mut bench = Bench::new();
        let mut ops = bench.ops("cli");
        let c1 = capture_with_app(&mut ops, "quarterly invoice", "com.apple.Safari", "Safari");
        index_item(&mut ops, c1, "embeddinggemma-2-q4", "v1", &unit_vec(64, 0));

        let sock_dir = tempfile::tempdir().unwrap();
        let mismatch_sock = sock_dir.path().join("mismatch.sock");
        let srv = spawn_mock_sense(&mismatch_sock, "embeddinggemma-2-q4", "v2", unit_vec(64, 0));
        let invoice_query = ops.store.parse_query("invoice", ops.clock).unwrap();
        let mismatch = search_meaning_at(
            &ops,
            &invoice_query,
            5,
            0.25,
            &HashSet::new(),
            &mismatch_sock,
            false,
        )
        .unwrap();
        let _ = srv.join().unwrap();
        assert_eq!(mismatch.status, MeaningStatus::ModelMismatch);
        assert!(mismatch.items.is_empty());
        assert!(
            mismatch
                .note
                .as_deref()
                .is_some_and(|n| n.contains("model mismatch"))
        );

        let missing_sock = sock_dir.path().join("does-not-exist.sock");
        let missing = search_meaning_at(
            &ops,
            &invoice_query,
            5,
            0.25,
            &HashSet::new(),
            &missing_sock,
            false,
        )
        .unwrap();
        assert_eq!(missing.status, MeaningStatus::SenseUnavailable);
        assert!(missing.items.is_empty());
        assert!(
            missing
                .note
                .as_deref()
                .is_some_and(|n| n.contains("shelf-sense serve"))
        );
    }

    #[test]
    fn invalid_min_score_fails_with_invalid_argument() {
        let mut bench = Bench::new();
        let mut ops = bench.ops("cli");
        for bad in ["abc", "1.5", "-1.2", "NaN", "inf"] {
            let words: Vec<String> = ["find", "--meaning", "--min-score", bad, "invoice"]
                .into_iter()
                .map(ToOwned::to_owned)
                .collect();
            let Ok(Invocation::Run { command, args, .. }) = parse_cli(&words) else {
                panic!("failed to parse find --min-score {bad}");
            };
            let err = run(&mut ops, command, &args, Surface::Cli).unwrap_err();
            assert_eq!(err.code, WireErrorCode::InvalidArgument, "value={bad}");
        }
    }

    fn capture_png(ops: &mut ShelfOps<'_>, bundle_id: &str, app_name: &str) -> ItemId {
        // Minimal valid 1x1 PNG header bytes (enough for image classification).
        let png: Vec<u8> = vec![
            0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1f, 0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae,
            0x42, 0x60, 0x82,
        ];
        let raw = vec![vec![RawRepresentation {
            uti: "public.png".to_owned(),
            bytes: png,
        }]];
        let src = IngestSourceApp {
            bundle_id: bundle_id.to_owned(),
            name: app_name.to_owned(),
            accent_argb: None,
            icon_png: None,
        };
        let outcome = ingest_clipboard_items(
            ops.store,
            &raw,
            Some(&src),
            &PrivacyPolicy::default(),
            &ops.device_id,
            ops.clock,
            &IngestOptions::default(),
        )
        .unwrap();
        match outcome {
            shelf_store::IngestOutcome::Stored { item, .. } => item.id,
            other => panic!("unexpected ingest outcome: {other:?}"),
        }
    }

    fn capture_with_actor(
        ops: &mut ShelfOps<'_>,
        text: &str,
        bundle_id: &str,
        actor: Option<ActorMeta>,
        device_id: &DeviceId,
    ) -> ItemId {
        let raw = vec![vec![RawRepresentation {
            uti: "public.utf8-plain-text".to_owned(),
            bytes: text.as_bytes().to_vec(),
        }]];
        let src = IngestSourceApp {
            bundle_id: bundle_id.to_owned(),
            name: "Helper".to_owned(),
            accent_argb: None,
            icon_png: None,
        };
        let options = IngestOptions::default();
        let outcome = ingest_clipboard_items_with_provenance(
            ops.store,
            &raw,
            Some(&src),
            &PrivacyPolicy::default(),
            device_id,
            ops.clock,
            &IngestMeta {
                options: &options,
                actor: actor.as_ref(),
                provenance: None,
            },
        )
        .unwrap();
        match outcome {
            shelf_store::IngestOutcome::Stored { item, .. } => item.id,
            other => panic!("unexpected ingest outcome: {other:?}"),
        }
    }

    #[test]
    fn find_meaning_filters_inline_kind_and_embeds_only_free_text() {
        let mut bench = Bench::new();
        let mut ops = bench.ops("cli");
        let text_hit = capture_with_app(
            &mut ops,
            "monthly billing statement",
            "com.apple.mail",
            "Mail",
        );
        let image_hit = capture_png(&mut ops, "com.apple.Preview", "Preview");

        let dim = 64;
        // Text clip scores strictly higher than the image clip, so it would win if kind:image
        // were ignored during meaning filtering.
        index_item(
            &mut ops,
            text_hit,
            "embeddinggemma-2-q4",
            "v1",
            &unit_vec(dim, 0),
        );
        index_item(
            &mut ops,
            image_hit,
            "embeddinggemma-2-q4",
            "v1",
            &blend_vec(dim, 0, 0.85, 1, 0.5268),
        );

        let sock = ops.data_dir.join(SENSE_SOCKET_FILENAME);
        let srv = spawn_mock_sense(&sock, "embeddinggemma-2-q4", "v1", unit_vec(dim, 0));

        let words: Vec<String> = ["find", "--meaning", "kind:image invoice"]
            .into_iter()
            .map(ToOwned::to_owned)
            .collect();
        let Ok(Invocation::Run { command, args, .. }) = parse_cli(&words) else {
            panic!("failed to parse find --meaning kind:image invoice");
        };
        let reply = run(&mut ops, command, &args, Surface::Cli).unwrap();
        assert_eq!(srv.join().unwrap(), "invoice");
        assert_eq!(reply.exit_code, 0);
        assert_eq!(reply.json["meaning_status"], "ok");
        let hits = reply.json["meaning_items"].as_array().unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0]["id"], image_hit.to_string());

        // Filter-only query must skip meaning search entirely without touching sense.sock.
        let filter_only_words: Vec<String> = ["find", "--meaning", "kind:image"]
            .into_iter()
            .map(ToOwned::to_owned)
            .collect();
        let Ok(Invocation::Run { command, args, .. }) = parse_cli(&filter_only_words) else {
            panic!("failed to parse filter-only find --meaning");
        };
        let filter_only_reply = run(&mut ops, command, &args, Surface::Cli).unwrap();
        assert_eq!(filter_only_reply.exit_code, 0);
        assert!(filter_only_reply.json.get("meaning_status").is_none());
    }

    #[test]
    fn meaning_respects_actor_kind_and_other_device_filters() {
        let mut bench = Bench::new();
        let mut ops = bench.ops("cli");
        let local_device = ops.device_id.clone();
        let remote_device = DeviceId::new("remote-linux");

        let human_clip = capture_with_actor(
            &mut ops,
            "quarterly finance report",
            "com.apple.mail",
            Some(ActorMeta {
                kind: ActorKind::Human,
                attestation: ActorAttestation::Observed,
                name: None,
                bundle_id: Some("com.apple.mail".to_owned()),
            }),
            &local_device,
        );
        // Agent-authored WITHOUT an `agent.` bundle prefix, verifying real actor_kind filtering.
        let agent_clip = capture_with_actor(
            &mut ops,
            "automated budget digest",
            "com.example.Helper",
            Some(ActorMeta {
                kind: ActorKind::Agent,
                attestation: ActorAttestation::Observed,
                name: Some("codex".to_owned()),
                bundle_id: Some("com.example.Helper".to_owned()),
            }),
            &local_device,
        );
        let other_clip = capture_with_actor(
            &mut ops,
            "synced expense summary",
            "com.apple.Notes",
            Some(ActorMeta {
                kind: ActorKind::Human,
                attestation: ActorAttestation::Observed,
                name: None,
                bundle_id: Some("com.apple.Notes".to_owned()),
            }),
            &remote_device,
        );

        let dim = 64;
        index_item(
            &mut ops,
            human_clip,
            "embeddinggemma-2-q4",
            "v1",
            &unit_vec(dim, 0),
        );
        index_item(
            &mut ops,
            agent_clip,
            "embeddinggemma-2-q4",
            "v1",
            &blend_vec(dim, 0, 0.9, 1, 0.4359),
        );
        index_item(
            &mut ops,
            other_clip,
            "embeddinggemma-2-q4",
            "v1",
            &blend_vec(dim, 0, 0.8, 2, 0.6),
        );

        let sock_dir = tempfile::tempdir().unwrap();
        let cases = [
            ("from:agent invoice", agent_clip),
            ("from:me invoice", human_clip),
            ("from:other invoice", other_clip),
        ];
        for (idx, (raw_q, expected_id)) in cases.into_iter().enumerate() {
            let sock = sock_dir.path().join(format!("sense-{idx}.sock"));
            let srv = spawn_mock_sense(&sock, "embeddinggemma-2-q4", "v1", unit_vec(dim, 0));
            let parsed = ops.store.parse_query(raw_q, ops.clock).unwrap();
            let outcome =
                search_meaning_at(&ops, &parsed, 1, 0.25, &HashSet::new(), &sock, false).unwrap();
            assert_eq!(srv.join().unwrap(), "invoice", "query={raw_q}");
            assert_eq!(outcome.status, MeaningStatus::Ok, "query={raw_q}");
            assert_eq!(outcome.items.len(), 1, "query={raw_q}");
            assert_eq!(
                outcome.items[0].item.id,
                expected_id.to_string(),
                "query={raw_q}"
            );
        }
    }
}
