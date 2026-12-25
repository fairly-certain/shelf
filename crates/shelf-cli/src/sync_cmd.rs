//! Sovereign P2P E2EE sync CLI handlers (`shelf sync <subcommand>`).

use std::io::{BufRead, IsTerminal};
use std::net::SocketAddr;
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use shelf_core::{SystemClock, WireErrorCode};
use shelf_protocol::{DeviceId, FetchState, ItemId};
use shelf_store::{ShelfStore, StoreConfig, SyncPeerRecord};
use shelf_sync::{
    DEFAULT_SYNC_PORT, FetchCallback, PairingRequest, PairingTicket, PeerSyncReport, RelayPolicy,
    SyncNode, SyncNodeConfig, code_matches, default_device_label, detect_direct_addrs,
    load_or_create_secret_key, pairing_code, pending_pairings, request_pairing,
};

use crate::ipc::{ShelfNotifyEvent, notify_listener};
use crate::ops::CmdError;

/// Structured JSON output of `shelf sync status`.
#[derive(Debug, Serialize)]
pub struct SyncStatusOutput {
    pub endpoint_id: String,
    pub device_name: String,
    pub default_port: u16,
    pub advertised_addrs: Vec<String>,
    pub latest_sync_seq: i64,
    pub active_peers: usize,
    pub pending_peers: usize,
    pub revoked_peers: usize,
    pub peers: Vec<PeerOutput>,
}

/// A peer together with the code both machines show for it.
#[derive(Debug, Serialize)]
pub struct PeerOutput {
    #[serde(flatten)]
    pub peer: SyncPeerRecord,
    pub code: String,
}

/// Structured JSON output of `shelf sync ticket`.
#[derive(Debug, Serialize)]
pub struct SyncTicketOutput {
    pub endpoint_id: String,
    pub name: String,
    pub addrs: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    pub ticket: String,
}

/// Runs sync subcommands that do not require an externally opened [`ShelfStore`] (`ticket`, `now`,
/// `fetch`, `serve`), avoiding an extra unused SQLite handle.
pub fn run_standalone_sync_command(
    data_dir: &Path,
    device_id: &DeviceId,
    args: &[String],
) -> Result<serde_json::Value, CmdError> {
    let Some(subcmd) = args.first().map(String::as_str) else {
        return Err(CmdError::new(
            WireErrorCode::InvalidArgument,
            "usage: shelf sync <status|ticket|pair|pending|approve|reject|unpair|peers|now|fetch|serve|backfill>",
        ));
    };
    let rest = &args[1..];
    match subcmd {
        "ticket" => sync_ticket(data_dir, rest),
        "now" => sync_now(data_dir, device_id, rest),
        "fetch" => sync_fetch(data_dir, device_id, rest),
        "serve" => sync_serve(data_dir, device_id, rest),
        "backfill" => sync_backfill(data_dir, device_id, rest),
        other => Err(CmdError::new(
            WireErrorCode::InvalidArgument,
            format!("sync subcommand {other} requires store access"),
        )),
    }
}

/// Runs `shelf sync <subcommand>` and returns the pretty-printed JSON payload.
pub fn run_sync_command(
    store: &ShelfStore,
    data_dir: &Path,
    device_id: &DeviceId,
    args: &[String],
) -> Result<serde_json::Value, CmdError> {
    let Some(subcmd) = args.first().map(String::as_str) else {
        return Err(CmdError::new(
            WireErrorCode::InvalidArgument,
            "usage: shelf sync <status|ticket|pair|pending|approve|reject|unpair|peers|now|fetch|serve|backfill>",
        ));
    };
    let rest = &args[1..];

    match subcmd {
        "status" => sync_status(store, data_dir),
        "ticket" => sync_ticket(data_dir, rest),
        "pair" => sync_pair(store, data_dir, rest),
        "pending" => to_json(&pending_pairings(store, data_dir).map_err(internal)?),
        "approve" => {
            let stdin = std::io::stdin();
            if stdin.is_terminal() && std::io::stderr().is_terminal() {
                sync_approve(store, data_dir, rest, Some(&mut stdin.lock()))
            } else {
                sync_approve(store, data_dir, rest, None)
            }
        }
        "reject" => sync_reject(store, data_dir, rest),
        "unpair" => sync_unpair(store, data_dir, rest),
        "peers" => sync_peers(store, data_dir, rest),
        "now" => sync_now(data_dir, device_id, rest),
        "fetch" => sync_fetch(data_dir, device_id, rest),
        "serve" => sync_serve(data_dir, device_id, rest),
        "backfill" => sync_backfill(data_dir, device_id, rest),
        other => Err(CmdError::new(
            WireErrorCode::InvalidArgument,
            format!("unknown sync subcommand: {other}"),
        )),
    }
}

fn internal(err: impl std::fmt::Display) -> CmdError {
    CmdError::new(WireErrorCode::Internal, err.to_string())
}

fn to_json(value: &impl Serialize) -> Result<serde_json::Value, CmdError> {
    serde_json::to_value(value).map_err(internal)
}

/// Who asked, for the audit log.
fn actor() -> String {
    std::env::var("SHELF_AGENT").unwrap_or_else(|_| "cli".to_owned())
}

fn with_code(peer: SyncPeerRecord, own_id: &str) -> PeerOutput {
    PeerOutput {
        code: pairing_code(own_id, &peer.endpoint_id),
        peer,
    }
}

fn sync_status(store: &ShelfStore, data_dir: &Path) -> Result<serde_json::Value, CmdError> {
    let key = load_or_create_secret_key(data_dir).map_err(internal)?;
    let own_id = key.public().to_string();
    let all_peers = store.list_sync_peers(true)?;
    let active_peers = all_peers.iter().filter(|p| p.is_active()).count();
    let revoked_peers = all_peers.iter().filter(|p| p.revoked).count();
    let pending_peers = all_peers.len() - active_peers - revoked_peers;
    let out = SyncStatusOutput {
        device_name: default_device_label(),
        default_port: DEFAULT_SYNC_PORT,
        advertised_addrs: detect_direct_addrs(DEFAULT_SYNC_PORT)
            .into_iter()
            .map(|a| a.to_string())
            .collect(),
        latest_sync_seq: store.latest_sync_seq()?,
        active_peers,
        pending_peers,
        revoked_peers,
        peers: all_peers
            .into_iter()
            .map(|peer| with_code(peer, &own_id))
            .collect(),
        endpoint_id: own_id,
    };
    serde_json::to_value(&out).map_err(|e| CmdError::new(WireErrorCode::Internal, e.to_string()))
}

fn sync_ticket(data_dir: &Path, args: &[String]) -> Result<serde_json::Value, CmdError> {
    let mut name: Option<String> = None;
    let mut port: u16 = DEFAULT_SYNC_PORT;
    let mut extra_addrs: Vec<SocketAddr> = Vec::new();
    let mut relay_url: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--name" => {
                i += 1;
                name = Some(
                    args.get(i)
                        .ok_or_else(|| {
                            CmdError::new(WireErrorCode::InvalidArgument, "--name requires a value")
                        })?
                        .clone(),
                );
            }
            "--port" => {
                i += 1;
                let raw = args.get(i).ok_or_else(|| {
                    CmdError::new(WireErrorCode::InvalidArgument, "--port requires an integer")
                })?;
                port = raw.parse::<u16>().map_err(|_| {
                    CmdError::new(
                        WireErrorCode::InvalidArgument,
                        format!("invalid port: {raw}"),
                    )
                })?;
            }
            "--addr" => {
                i += 1;
                let raw = args.get(i).ok_or_else(|| {
                    CmdError::new(WireErrorCode::InvalidArgument, "--addr requires IP:PORT")
                })?;
                let parsed: SocketAddr = raw.parse().map_err(|_| {
                    CmdError::new(
                        WireErrorCode::InvalidArgument,
                        format!("invalid socket addr: {raw}"),
                    )
                })?;
                if !extra_addrs.contains(&parsed) {
                    extra_addrs.push(parsed);
                }
            }
            "--relay" => {
                i += 1;
                relay_url = Some(
                    args.get(i)
                        .ok_or_else(|| {
                            CmdError::new(WireErrorCode::InvalidArgument, "--relay requires a URL")
                        })?
                        .clone(),
                );
            }
            "--json" => {}
            other => {
                return Err(CmdError::new(
                    WireErrorCode::InvalidArgument,
                    format!("unknown sync ticket flag: {other}"),
                ));
            }
        }
        i += 1;
    }

    let key = load_or_create_secret_key(data_dir)
        .map_err(|e| CmdError::new(WireErrorCode::Internal, e.to_string()))?;
    let mut addrs = detect_direct_addrs(port);
    for a in extra_addrs {
        if !addrs.contains(&a) {
            addrs.push(a);
        }
    }
    if addrs.is_empty() && relay_url.is_none() {
        return Err(CmdError::new(
            WireErrorCode::InvalidArgument,
            "could not detect a local LAN/Tailscale IP; pass --addr <IP:PORT>",
        ));
    }

    let label = name.unwrap_or_else(default_device_label);
    let ticket = PairingTicket::new(key.public(), label, addrs, relay_url)
        .map_err(|e| CmdError::new(WireErrorCode::InvalidArgument, e.to_string()))?;
    let out = SyncTicketOutput {
        endpoint_id: ticket.endpoint_id.to_string(),
        name: ticket.name.clone(),
        addrs: ticket.addrs.iter().map(ToString::to_string).collect(),
        relay_url: ticket.relay_url.clone(),
        ticket: ticket.to_uri(),
    };
    serde_json::to_value(&out).map_err(|e| CmdError::new(WireErrorCode::Internal, e.to_string()))
}

fn sync_pair(
    store: &ShelfStore,
    data_dir: &Path,
    args: &[String],
) -> Result<serde_json::Value, CmdError> {
    let mut ticket_uri: Option<String> = None;
    let mut name_override: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--name" => {
                i += 1;
                name_override = Some(
                    args.get(i)
                        .ok_or_else(|| {
                            CmdError::new(WireErrorCode::InvalidArgument, "--name requires a value")
                        })?
                        .clone(),
                );
            }
            "--json" => {}
            pos if !pos.starts_with('-') && ticket_uri.is_none() => {
                ticket_uri = Some(pos.to_owned());
            }
            other => {
                return Err(CmdError::new(
                    WireErrorCode::InvalidArgument,
                    format!("unknown sync pair argument: {other}"),
                ));
            }
        }
        i += 1;
    }

    let raw_uri = ticket_uri.ok_or_else(|| {
        CmdError::new(
            WireErrorCode::InvalidArgument,
            "usage: shelf sync pair <shelf://pair?...> [--name NAME]",
        )
    })?;
    let ticket = PairingTicket::parse_uri(&raw_uri)
        .map_err(|e| CmdError::new(WireErrorCode::InvalidArgument, e.to_string()))?;
    let own_id = load_or_create_secret_key(data_dir)
        .map_err(internal)?
        .public();
    let peer = request_pairing(
        store,
        own_id,
        &ticket,
        name_override.as_deref(),
        &actor(),
        &SystemClock,
    )
    .map_err(|e| CmdError::new(WireErrorCode::InvalidArgument, e.to_string()))?;
    let _ = notify_listener(data_dir, &ShelfNotifyEvent::SyncUpdated);
    let approved = peer.is_active();
    let mut out = to_json(&with_code(peer, &own_id.to_string()))?;
    if let Some(fields) = out.as_object_mut() {
        let next = if approved {
            "Already approved. Its name and addresses were updated."
        } else {
            "Nothing is shared yet. A person must approve this in Shelf, or by running \
             `shelf sync approve` in a terminal, on both machines."
        };
        fields.insert("approved".to_owned(), approved.into());
        fields.insert("next".to_owned(), next.into());
    }
    Ok(out)
}

/// Approves a waiting pairing once a person has typed the code the other machine shows. `terminal`
/// is `None` when nobody is there to type.
fn sync_approve(
    store: &ShelfStore,
    data_dir: &Path,
    args: &[String],
    terminal: Option<&mut dyn BufRead>,
) -> Result<serde_json::Value, CmdError> {
    let Some(terminal) = terminal else {
        return Err(CmdError::new(
            WireErrorCode::PolicyDenied,
            "a person has to approve a pairing: use the Shelf app, or run this in a terminal",
        ));
    };
    let request = one_pending(store, data_dir, args)?;
    eprintln!(
        "Pair with \"{}\" ({})?\nEvery clip you copy will be sent to it.\n\
         Type the code the other machine shows (`shelf sync peers --all` there):",
        printable(&request.name),
        request.addrs.join(", ")
    );
    let mut typed = String::new();
    terminal.read_line(&mut typed).map_err(internal)?;
    if !code_matches(&typed, &request.code) {
        return Err(CmdError::new(
            WireErrorCode::PolicyDenied,
            "that is not the code for this pairing. Nothing was approved",
        ));
    }
    let approved = store.approve_peer(&request.endpoint_id, "person (terminal)", &SystemClock)?;
    let _ = notify_listener(data_dir, &ShelfNotifyEvent::SyncUpdated);
    Ok(serde_json::json!({ "endpoint_id": request.endpoint_id, "approved": approved }))
}

fn sync_reject(
    store: &ShelfStore,
    data_dir: &Path,
    args: &[String],
) -> Result<serde_json::Value, CmdError> {
    let request = one_pending(store, data_dir, args)?;
    let rejected = store.reject_peer(&request.endpoint_id, &actor(), &SystemClock)?;
    let _ = notify_listener(data_dir, &ShelfNotifyEvent::SyncUpdated);
    Ok(serde_json::json!({ "endpoint_id": request.endpoint_id, "rejected": rejected }))
}

/// The request named by its endpoint in `args`, or the only one waiting.
fn one_pending(
    store: &ShelfStore,
    data_dir: &Path,
    args: &[String],
) -> Result<PairingRequest, CmdError> {
    let wanted = args.iter().find(|arg| !arg.starts_with('-'));
    let mut waiting = pending_pairings(store, data_dir).map_err(internal)?;
    waiting.retain(|request| wanted.is_none_or(|id| *id == request.endpoint_id));
    match (waiting.pop(), waiting.is_empty()) {
        (Some(only), true) => Ok(only),
        (None, _) => Err(CmdError::new(
            WireErrorCode::NotFound,
            "no such pairing request is waiting (see `shelf sync pending`)",
        )),
        (Some(_), false) => Err(CmdError::new(
            WireErrorCode::InvalidArgument,
            "several requests are waiting: name one by its endpoint_id (see `shelf sync pending`)",
        )),
    }
}

/// A ticket's name comes from the other machine, so keep it from drawing over the prompt.
fn printable(name: &str) -> String {
    name.chars().filter(|c| !c.is_control()).collect()
}

fn sync_unpair(
    store: &ShelfStore,
    data_dir: &Path,
    args: &[String],
) -> Result<serde_json::Value, CmdError> {
    let endpoint_id = args.first().map(String::as_str).ok_or_else(|| {
        CmdError::new(
            WireErrorCode::InvalidArgument,
            "usage: shelf sync unpair <endpoint_id>",
        )
    })?;
    let revoked = store.revoke_sync_peer(endpoint_id, &actor(), &SystemClock)?;
    let _ = notify_listener(data_dir, &ShelfNotifyEvent::SyncUpdated);
    Ok(serde_json::json!({
        "endpoint_id": endpoint_id,
        "revoked": revoked,
    }))
}

fn sync_peers(
    store: &ShelfStore,
    data_dir: &Path,
    args: &[String],
) -> Result<serde_json::Value, CmdError> {
    let include_all = args.iter().any(|a| a == "--all");
    let own_id = load_or_create_secret_key(data_dir)
        .map_err(internal)?
        .public()
        .to_string();
    let peers: Vec<PeerOutput> = store
        .list_sync_peers(include_all)?
        .into_iter()
        .map(|peer| with_code(peer, &own_id))
        .collect();
    to_json(&peers)
}

fn sync_now(
    data_dir: &Path,
    device_id: &DeviceId,
    args: &[String],
) -> Result<serde_json::Value, CmdError> {
    let mut peer_filter: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--peer" => {
                i += 1;
                peer_filter = Some(
                    args.get(i)
                        .ok_or_else(|| {
                            CmdError::new(
                                WireErrorCode::InvalidArgument,
                                "--peer requires an endpoint_id",
                            )
                        })?
                        .clone(),
                );
            }
            "--json" => {}
            other => {
                return Err(CmdError::new(
                    WireErrorCode::InvalidArgument,
                    format!("unknown sync now flag: {other}"),
                ));
            }
        }
        i += 1;
    }

    let rt = build_sync_runtime()?;
    let reports: Vec<PeerSyncReport> = rt.block_on(async {
        let mut cfg = SyncNodeConfig::desktop(data_dir.to_path_buf(), device_id.clone());
        // Ephemeral UDP port so `shelf sync now` never collides with a running `Shelf.app`.
        cfg.port = 0;
        cfg.sync_interval = None;
        let node = SyncNode::start(cfg)
            .await
            .map_err(|e| CmdError::new(WireErrorCode::Internal, e.to_string()))?;
        let res = node
            .sync_now(peer_filter.as_deref())
            .await
            .map_err(|e| CmdError::new(WireErrorCode::Internal, e.to_string()));
        node.shutdown().await;
        res
    })?;

    if reports.iter().any(|r| r.pulled_applied > 0) {
        let _ = notify_listener(data_dir, &ShelfNotifyEvent::SyncUpdated);
    }

    serde_json::to_value(&reports)
        .map_err(|e| CmdError::new(WireErrorCode::Internal, e.to_string()))
}

fn sync_backfill(
    data_dir: &Path,
    device_id: &DeviceId,
    args: &[String],
) -> Result<serde_json::Value, CmdError> {
    let mut dry_run = false;
    let mut limit: Option<usize> = None;
    let mut json_output = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dry-run" => dry_run = true,
            "--json" => json_output = true,
            "--limit" => {
                i += 1;
                let raw = args.get(i).ok_or_else(|| {
                    CmdError::new(
                        WireErrorCode::InvalidArgument,
                        "--limit requires a whole number",
                    )
                })?;
                let parsed = raw.parse::<usize>().map_err(|_| {
                    CmdError::new(
                        WireErrorCode::InvalidArgument,
                        format!("invalid --limit: {raw}"),
                    )
                })?;
                limit = Some(parsed);
            }
            other => {
                return Err(CmdError::new(
                    WireErrorCode::InvalidArgument,
                    format!("unknown sync backfill flag: {other}"),
                ));
            }
        }
        i += 1;
    }

    let mut store = ShelfStore::open(&StoreConfig::new(data_dir.to_path_buf()), device_id.clone())?;
    let report = store.backfill_sync_ops(&SystemClock, limit, dry_run)?;
    if report.queued > 0 && !dry_run {
        let _ = notify_listener(data_dir, &ShelfNotifyEvent::SyncUpdated);
    }
    if !json_output {
        if dry_run {
            let planned = limit.map_or(report.eligible, |n| report.eligible.min(n as u64));
            eprintln!(
                "Backfill dry run: {} eligible ({planned} would be queued), DB {} bytes",
                report.eligible, report.db_bytes_before
            );
        } else {
            let delta = i128::from(report.db_bytes_after) - i128::from(report.db_bytes_before);
            eprintln!(
                "Backfill queued {} of {} eligible ({} skipped), DB {} -> {} bytes ({delta:+} bytes)",
                report.queued,
                report.eligible,
                report.skipped,
                report.db_bytes_before,
                report.db_bytes_after
            );
        }
    }
    to_json(&report)
}

fn sync_fetch(
    data_dir: &Path,
    device_id: &DeviceId,
    args: &[String],
) -> Result<serde_json::Value, CmdError> {
    let mut item_raw: Option<&str> = None;
    let mut wait = false;
    let mut json_output = false;
    let mut timeout_secs: u64 = 60;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => json_output = true,
            "--wait" => wait = true,
            "--timeout-secs" => {
                i += 1;
                let raw = args.get(i).ok_or_else(|| {
                    CmdError::new(
                        WireErrorCode::InvalidArgument,
                        "--timeout-secs requires a whole number",
                    )
                })?;
                timeout_secs = raw.parse::<u64>().map_err(|_| {
                    CmdError::new(
                        WireErrorCode::InvalidArgument,
                        format!("invalid --timeout-secs: {raw}"),
                    )
                })?;
            }
            pos if !pos.starts_with('-') && item_raw.is_none() => {
                item_raw = Some(pos);
            }
            other => {
                return Err(CmdError::new(
                    WireErrorCode::InvalidArgument,
                    format!(
                        "usage: shelf sync fetch <item-id> [--wait] [--timeout-secs N] [--json] (unexpected {other})"
                    ),
                ));
            }
        }
        i += 1;
    }
    let Some(raw) = item_raw else {
        return Err(CmdError::new(
            WireErrorCode::InvalidArgument,
            "usage: shelf sync fetch <item-id> [--wait] [--timeout-secs N] [--json]",
        ));
    };
    let id = ItemId::from_str(raw)
        .map_err(|e| CmdError::new(WireErrorCode::InvalidArgument, e.to_string()))?;

    let rt = build_sync_runtime()?;
    let state = rt.block_on(async {
        let mut cfg = SyncNodeConfig::desktop(data_dir.to_path_buf(), device_id.clone());
        cfg.port = 0;
        cfg.sync_interval = None;
        let node = SyncNode::start(cfg).await.map_err(internal)?;
        let last_pct = Arc::new(std::sync::Mutex::new(None::<u64>));
        let callback: FetchCallback = if json_output {
            Arc::new(|_, _| {})
        } else {
            let last_pct = Arc::clone(&last_pct);
            Arc::new(move |_, st| match st {
                FetchState::Fetching {
                    received_bytes,
                    total_bytes,
                } => {
                    if let Some(pct) = received_bytes.saturating_mul(100).checked_div(total_bytes) {
                        let mut guard = last_pct
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if *guard != Some(pct) {
                            *guard = Some(pct);
                            eprintln!("Fetching {received_bytes}/{total_bytes} bytes ({pct}%)");
                        }
                    } else if received_bytes > 0 {
                        eprintln!("Fetching {received_bytes} bytes...");
                    }
                }
                FetchState::Done => eprintln!("Fetch complete."),
                FetchState::Offline => {}
                FetchState::Gone => eprintln!("Clip is no longer available on paired devices."),
                FetchState::Changed => eprintln!("Original file changed since it was copied."),
                FetchState::Cancelled => eprintln!("Fetch cancelled."),
                FetchState::Failed { ref message } => eprintln!("Fetch failed: {message}"),
            })
        };

        let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs.max(1));
        let state = loop {
            let attempt = node.fetch_item(id, &callback).await;
            if attempt != FetchState::Offline || !wait {
                break attempt;
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                if !json_output {
                    eprintln!("Still offline after {timeout_secs}s; giving up.");
                }
                break attempt;
            }
            if !json_output {
                eprintln!("Peer offline; retrying in 5s...");
            }
            tokio::time::sleep(Duration::from_secs(5).min(deadline.saturating_duration_since(now)))
                .await;
        };
        if state == FetchState::Offline && !wait && !json_output {
            eprintln!("Peer offline. Retry with --wait to wait for it to come online.");
        }
        node.shutdown().await;
        Ok::<FetchState, CmdError>(state)
    })?;
    if state == FetchState::Done {
        let _ = notify_listener(data_dir, &ShelfNotifyEvent::SyncUpdated);
    }
    let mut out = to_json(&state)?;
    if let Some(fields) = out.as_object_mut() {
        fields.insert("item_id".to_owned(), id.to_string().into());
    }
    Ok(out)
}

fn sync_serve(
    data_dir: &Path,
    device_id: &DeviceId,
    args: &[String],
) -> Result<serde_json::Value, CmdError> {
    let mut port: u16 = DEFAULT_SYNC_PORT;
    let mut interval_secs: u64 = 3;
    let mut duration_secs: Option<u64> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--port" => {
                i += 1;
                let raw = args.get(i).ok_or_else(|| {
                    CmdError::new(WireErrorCode::InvalidArgument, "--port requires an integer")
                })?;
                port = raw.parse::<u16>().map_err(|_| {
                    CmdError::new(
                        WireErrorCode::InvalidArgument,
                        format!("invalid port: {raw}"),
                    )
                })?;
            }
            "--interval-secs" => {
                i += 1;
                let raw = args.get(i).ok_or_else(|| {
                    CmdError::new(
                        WireErrorCode::InvalidArgument,
                        "--interval-secs requires an integer",
                    )
                })?;
                interval_secs = raw.parse::<u64>().map_err(|_| {
                    CmdError::new(
                        WireErrorCode::InvalidArgument,
                        format!("invalid --interval-secs: {raw}"),
                    )
                })?;
            }
            "--duration-secs" => {
                i += 1;
                let raw = args.get(i).ok_or_else(|| {
                    CmdError::new(
                        WireErrorCode::InvalidArgument,
                        "--duration-secs requires an integer",
                    )
                })?;
                duration_secs = Some(raw.parse::<u64>().map_err(|_| {
                    CmdError::new(
                        WireErrorCode::InvalidArgument,
                        format!("invalid --duration-secs: {raw}"),
                    )
                })?);
            }
            other => {
                return Err(CmdError::new(
                    WireErrorCode::InvalidArgument,
                    format!("unknown sync serve flag: {other}"),
                ));
            }
        }
        i += 1;
    }

    let rt = build_sync_runtime()?;
    let data_dir_buf = data_dir.to_path_buf();
    let notify_dir = data_dir_buf.clone();
    let (endpoint_id, bound_port) = rt.block_on(async move {
        let mut cfg = SyncNodeConfig::desktop(data_dir_buf, device_id.clone());
        cfg.port = port;
        cfg.relay_policy = RelayPolicy::Disabled;
        cfg.sync_interval = Some(Duration::from_secs(interval_secs.max(1)));
        cfg.on_remote_mutation = Some(Arc::new(move || {
            let _ = notify_listener(&notify_dir, &ShelfNotifyEvent::SyncUpdated);
        }));
        let node = SyncNode::start(cfg)
            .await
            .map_err(|e| CmdError::new(WireErrorCode::Internal, e.to_string()))?;
        let eid = node.endpoint_id().to_string();
        let bp = node.bound_port();

        if let Some(secs) = duration_secs {
            tokio::time::sleep(Duration::from_secs(secs)).await;
        } else {
            // Wait until killed by SIGINT/SIGTERM via sleep loop (minimal tokio features).
            std::future::pending::<()>().await;
        }
        node.shutdown().await;
        Ok::<(String, u16), CmdError>((eid, bp))
    })?;

    Ok(serde_json::json!({
        "endpoint_id": endpoint_id,
        "bound_port": bound_port,
        "stopped": true,
    }))
}

fn build_sync_runtime() -> Result<tokio::runtime::Runtime, CmdError> {
    tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(4)
        .enable_all()
        .build()
        .map_err(|e| CmdError::new(WireErrorCode::Internal, format!("sync runtime error: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pairing_is_approved_only_by_typing_the_code_in_a_terminal() {
        let (here, there) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let device = DeviceId::new("mac-test");
        let store =
            ShelfStore::open(&StoreConfig::new(here.path().to_path_buf()), device.clone()).unwrap();
        let run = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(ToString::to_string).collect();
            run_sync_command(&store, here.path(), &device, &args)
        };
        let ticket = sync_ticket(
            there.path(),
            &["--addr".to_owned(), "127.0.0.1:9".to_owned()],
        )
        .unwrap();

        let made = run(&["pair", ticket["ticket"].as_str().unwrap()]).unwrap();
        assert_eq!(made["approved"], false);
        assert!(store.list_sync_peers(false).unwrap().is_empty());
        let waiting = run(&["pending"]).unwrap();
        let code = waiting[0]["code"].as_str().unwrap().to_owned();
        assert_eq!(made["code"], code);

        let approve = |typed: Option<&str>| {
            let mut typed = typed.map(str::as_bytes);
            let terminal = typed.as_mut().map(|t| t as &mut dyn BufRead);
            sync_approve(&store, here.path(), &[], terminal)
        };
        for refused in [None, Some(""), Some("0000-0000-0000\n")] {
            assert_eq!(
                approve(refused).unwrap_err().code,
                WireErrorCode::PolicyDenied
            );
            assert!(store.list_sync_peers(false).unwrap().is_empty());
        }
        assert_eq!(
            approve(Some(&format!("{code}\n"))).unwrap()["approved"],
            true
        );
        assert_eq!(store.list_sync_peers(false).unwrap().len(), 1);
        assert_eq!(run(&["status"]).unwrap()["active_peers"], 1);
    }
}
