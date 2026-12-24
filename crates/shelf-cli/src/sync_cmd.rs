//! Sovereign P2P E2EE sync CLI handlers (`shelf sync status|ticket|pair|unpair|peers|now|fetch|serve`).

use std::net::SocketAddr;
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use shelf_core::{Clock, SystemClock, WireErrorCode};
use shelf_protocol::{ContentHash, DeviceId};
use shelf_store::{ShelfStore, SyncPeerRecord};
use shelf_sync::{
    DEFAULT_SYNC_PORT, MAX_FETCH_BLOB_BYTES, PairingTicket, PeerSyncReport, RelayPolicy, SyncNode,
    SyncNodeConfig, default_device_label, detect_direct_addrs, load_or_create_secret_key,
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
    pub revoked_peers: usize,
    pub peers: Vec<SyncPeerRecord>,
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
            "usage: shelf sync <status|ticket|pair|unpair|peers|now|fetch|serve>",
        ));
    };
    let rest = &args[1..];
    match subcmd {
        "ticket" => sync_ticket(data_dir, rest),
        "now" => sync_now(data_dir, device_id, rest),
        "fetch" => sync_fetch(data_dir, device_id, rest),
        "serve" => sync_serve(data_dir, device_id, rest),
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
            "usage: shelf sync <status|ticket|pair|unpair|peers|now|fetch|serve>",
        ));
    };
    let rest = &args[1..];

    match subcmd {
        "status" => sync_status(store, data_dir),
        "ticket" => sync_ticket(data_dir, rest),
        "pair" => sync_pair(store, data_dir, rest),
        "unpair" => sync_unpair(store, data_dir, rest),
        "peers" => sync_peers(store, rest),
        "now" => sync_now(data_dir, device_id, rest),
        "fetch" => sync_fetch(data_dir, device_id, rest),
        "serve" => sync_serve(data_dir, device_id, rest),
        other => Err(CmdError::new(
            WireErrorCode::InvalidArgument,
            format!("unknown sync subcommand: {other}"),
        )),
    }
}

fn sync_status(store: &ShelfStore, data_dir: &Path) -> Result<serde_json::Value, CmdError> {
    let key = load_or_create_secret_key(data_dir)
        .map_err(|e| CmdError::new(WireErrorCode::Internal, e.to_string()))?;
    let all_peers = store.list_sync_peers(true)?;
    let active_peers = all_peers.iter().filter(|p| !p.revoked).count();
    let revoked_peers = all_peers.len() - active_peers;
    let out = SyncStatusOutput {
        endpoint_id: key.public().to_string(),
        device_name: default_device_label(),
        default_port: DEFAULT_SYNC_PORT,
        advertised_addrs: detect_direct_addrs(DEFAULT_SYNC_PORT)
            .into_iter()
            .map(|a| a.to_string())
            .collect(),
        latest_sync_seq: store.latest_sync_seq()?,
        active_peers,
        revoked_peers,
        peers: all_peers,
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
    let my_key = load_or_create_secret_key(data_dir)
        .map_err(|e| CmdError::new(WireErrorCode::Internal, e.to_string()))?;
    if ticket.endpoint_id == my_key.public() {
        return Err(CmdError::new(
            WireErrorCode::InvalidArgument,
            "cannot pair a device with itself",
        ));
    }

    let name = name_override
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&ticket.name)
        .to_owned();
    let record = SyncPeerRecord {
        endpoint_id: ticket.endpoint_id.to_string(),
        name,
        addrs: ticket.addrs.iter().map(ToString::to_string).collect(),
        relay_url: ticket.relay_url,
        last_pulled_seq: 0,
        last_pushed_seq: 0,
        last_seen_ms: None,
        created_at_ms: SystemClock.now_unix_ms(),
        revoked: false,
    };
    store.upsert_sync_peer(&record)?;
    let _ = notify_listener(data_dir, &ShelfNotifyEvent::SyncUpdated);
    serde_json::to_value(&record).map_err(|e| CmdError::new(WireErrorCode::Internal, e.to_string()))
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
    let revoked = store.revoke_sync_peer(endpoint_id)?;
    let _ = notify_listener(data_dir, &ShelfNotifyEvent::SyncUpdated);
    Ok(serde_json::json!({
        "endpoint_id": endpoint_id,
        "revoked": revoked,
    }))
}

fn sync_peers(store: &ShelfStore, args: &[String]) -> Result<serde_json::Value, CmdError> {
    let include_revoked = args.iter().any(|a| a == "--all");
    let peers = store.list_sync_peers(include_revoked)?;
    serde_json::to_value(&peers).map_err(|e| CmdError::new(WireErrorCode::Internal, e.to_string()))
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

fn sync_fetch(
    data_dir: &Path,
    device_id: &DeviceId,
    args: &[String],
) -> Result<serde_json::Value, CmdError> {
    let mut hash_hex: Option<String> = None;
    let mut max_bytes: u64 = MAX_FETCH_BLOB_BYTES;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--max-bytes" => {
                i += 1;
                let raw = args.get(i).ok_or_else(|| {
                    CmdError::new(
                        WireErrorCode::InvalidArgument,
                        "--max-bytes requires an integer",
                    )
                })?;
                max_bytes = raw.parse::<u64>().map_err(|_| {
                    CmdError::new(
                        WireErrorCode::InvalidArgument,
                        format!("invalid --max-bytes: {raw}"),
                    )
                })?;
            }
            "--json" => {}
            pos if !pos.starts_with('-') && hash_hex.is_none() => {
                hash_hex = Some(pos.to_owned());
            }
            other => {
                return Err(CmdError::new(
                    WireErrorCode::InvalidArgument,
                    format!("unknown sync fetch flag: {other}"),
                ));
            }
        }
        i += 1;
    }
    let hex = hash_hex.ok_or_else(|| {
        CmdError::new(
            WireErrorCode::InvalidArgument,
            "usage: shelf sync fetch <blake3_hex>",
        )
    })?;
    let hash = ContentHash::from_str(&hex)
        .map_err(|e| CmdError::new(WireErrorCode::InvalidArgument, e.to_string()))?;

    let rt = build_sync_runtime()?;
    let fetched = rt.block_on(async {
        let mut cfg = SyncNodeConfig::desktop(data_dir.to_path_buf(), device_id.clone());
        cfg.port = 0;
        cfg.sync_interval = None;
        let node = SyncNode::start(cfg)
            .await
            .map_err(|e| CmdError::new(WireErrorCode::Internal, e.to_string()))?;
        let res = node
            .fetch_missing_blob(hash, max_bytes)
            .await
            .map_err(|e| CmdError::new(WireErrorCode::Internal, e.to_string()));
        node.shutdown().await;
        res
    })?;

    Ok(serde_json::json!({
        "hash": hash.to_hex(),
        "fetched": fetched,
    }))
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
        .enable_all()
        .build()
        .map_err(|e| CmdError::new(WireErrorCode::Internal, format!("sync runtime error: {e}")))
}
