//! Sync node lifecycle, peer lookup, pairing decisions, phone inbox RPC, and remote sync triggers.

use std::fmt;
use std::sync::Arc;

use shelf_protocol::{DeviceId, FetchState};
use shelf_store::{discover_local_inbox_url, is_local_inbox_listening, local_inbox_port};
use shelf_sync::{
    InboxRpcRequest, InboxRpcResponse, InboxTokenSummary, SyncNodeConfig, handle_local_inbox_rpc,
};

use crate::sync_bridge::SyncBridge;

use super::{Worker, WorkerCommand, WorkerEvent};

/// Who the audit log says decided a pairing.
const PAIRING_ACTOR: &str = "person";
/// Display name used when the local machine hosts `shelf inbox serve`.
pub(crate) const LOCAL_PHONE_HOST_NAME: &str = "This computer";

/// Host that runs (or could run) `shelf inbox serve` for phone pairing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PhoneHostTarget {
    Local,
    Peer { endpoint_id: String, name: String },
}

/// Latest readiness snapshot and active phone tokens for one host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PhoneHostView {
    pub(crate) target: PhoneHostTarget,
    pub(crate) host_name: String,
    pub(crate) inbox_running: bool,
    pub(crate) public_url: Option<String>,
    pub(crate) tokens: Vec<InboxTokenSummary>,
    pub(crate) error: Option<String>,
}

impl PhoneHostView {
    /// Returns `true` when the host's inbox is listening and advertises an HTTPS public URL.
    #[must_use]
    pub(crate) const fn is_ready(&self) -> bool {
        self.inbox_running && self.public_url.is_some()
    }
}

/// One-time pairing link and rendered QR bitmap held strictly in memory while Settings is open.
#[derive(Clone)]
pub(crate) struct ActivePhonePairing {
    pub(crate) target: PhoneHostTarget,
    pub(crate) host_name: String,
    pub(crate) device_name: String,
    pub(crate) token_id: String,
    pub(crate) setup_url: String,
    pub(crate) qr_pixels: rune::Pixels,
    pub(crate) qr_side: u32,
    pub(crate) copied: bool,
}

impl fmt::Debug for ActivePhonePairing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ActivePhonePairing")
            .field("target", &self.target)
            .field("host_name", &self.host_name)
            .field("device_name", &self.device_name)
            .field("token_id", &self.token_id)
            .field("setup_url", &"[REDACTED]")
            .field("qr_side", &self.qr_side)
            .field("copied", &self.copied)
            .finish()
    }
}

/// Chooses the next free default phone label (`"Phone"`, `"Phone 2"`, `"Phone 3"`, ...),
/// ignoring revoked tokens and matching active names case-insensitively.
#[must_use]
pub(crate) fn next_default_phone_name(existing: &[InboxTokenSummary]) -> String {
    let taken = |candidate: &str| {
        existing
            .iter()
            .filter(|t| t.revoked_at_ms.is_none())
            .any(|t| t.name.eq_ignore_ascii_case(candidate))
    };
    if !taken("Phone") {
        return "Phone".to_owned();
    }
    let mut n = 2usize;
    loop {
        let candidate = format!("Phone {n}");
        if !taken(&candidate) {
            return candidate;
        }
        n = n.saturating_add(1);
    }
}

impl Worker {
    pub(super) fn device_name(&self, id: &DeviceId) -> Option<String> {
        let key = id.as_str().rsplit(':').next().unwrap_or_default();
        self.sync_peers
            .iter()
            .find(|p| !key.is_empty() && p.endpoint_id.starts_with(key))
            .or_else(|| self.sync_peers.first())
            .map(|p| p.name.clone())
    }

    /// The person answered a device asking to be paired.
    pub(super) fn answer_pairing(&self, endpoint_id: &str, allow: bool) {
        let clock = self.clock.as_ref();
        let answered = if allow {
            self.store.approve_peer(endpoint_id, PAIRING_ACTOR, clock)
        } else {
            self.store.reject_peer(endpoint_id, PAIRING_ACTOR, clock)
        };
        if let Err(err) = answered {
            eprintln!("shelf-desktop: could not record the pairing answer ({err})");
        }
    }

    pub(super) fn sync_soon(&self) {
        if let Some(sync) = &self.sync {
            sync.trigger_sync_now();
        }
    }

    pub(super) fn reconcile_sync(&mut self) {
        if self.sync.as_ref().is_some_and(|bridge| !bridge.is_alive()) {
            self.sync = None;
        }
        self.sync_peers = self.store.list_sync_peers(false).unwrap_or_default();
        let peers = self.sync_peers.len();
        if peers > 0 && self.sync.is_none() {
            let inbox = self.inbox.clone();
            let on_mutation = Arc::new(move || drop(inbox.send(WorkerCommand::RemoteMutated)));
            let fetched = self.out.clone();
            let fetch_inbox = self.inbox.clone();
            let on_fetch = Arc::new(move |id, state| {
                if matches!(state, FetchState::Done) {
                    drop(fetch_inbox.send(WorkerCommand::RemoteMutated));
                }
                fetched.send(WorkerEvent::FetchUpdate { id, state });
            });
            let mut cfg = SyncNodeConfig::desktop(self.data_dir.clone(), self.device_id.clone());
            cfg.on_remote_mutation = Some(on_mutation);
            match SyncBridge::start(cfg, on_fetch) {
                Ok(bridge) => self.sync = Some(bridge),
                Err(err) => eprintln!("shelf-desktop: could not start sync node ({err})"),
            }
        } else if peers == 0
            && let Some(mut bridge) = self.sync.take()
        {
            bridge.shutdown();
        }
    }

    /// Probes the local inbox without spawning `tailscale` when nothing is listening and no
    /// public URL is saved in `settings`.
    fn local_inbox_probe(&self) -> (bool, Option<String>) {
        let port = local_inbox_port(&self.store);
        let running = is_local_inbox_listening(port);
        let public_url = if running || self.store.get_inbox_public_url().ok().flatten().is_some() {
            discover_local_inbox_url(&self.store, port)
        } else {
            None
        };
        (running, public_url)
    }

    pub(super) fn refresh_phone_pairing(&mut self, refresh_gen: u64) {
        self.reconcile_sync();
        let mut targets = Vec::with_capacity(1 + self.sync_peers.len());
        targets.push(PhoneHostTarget::Local);
        for peer in &self.sync_peers {
            targets.push(PhoneHostTarget::Peer {
                endpoint_id: peer.endpoint_id.clone(),
                name: peer.name.clone(),
            });
        }
        self.out.send(WorkerEvent::PhoneHostsReset {
            refresh_gen,
            targets,
        });

        // Probe local host immediately so Settings stays responsive even if a remote peer is off.
        let probe = self.local_inbox_probe();
        let local_view = match handle_local_inbox_rpc(
            &mut self.store,
            LOCAL_PHONE_HOST_NAME,
            InboxRpcRequest::Status,
            &probe,
        ) {
            InboxRpcResponse::Status(st) => PhoneHostView {
                target: PhoneHostTarget::Local,
                host_name: LOCAL_PHONE_HOST_NAME.to_owned(),
                inbox_running: st.inbox_running,
                public_url: st.public_url,
                tokens: st.tokens,
                error: None,
            },
            InboxRpcResponse::Error { message } => PhoneHostView {
                target: PhoneHostTarget::Local,
                host_name: LOCAL_PHONE_HOST_NAME.to_owned(),
                inbox_running: probe.0,
                public_url: probe.1,
                tokens: Vec::new(),
                error: Some(message),
            },
            other => PhoneHostView {
                target: PhoneHostTarget::Local,
                host_name: LOCAL_PHONE_HOST_NAME.to_owned(),
                inbox_running: probe.0,
                public_url: probe.1,
                tokens: Vec::new(),
                error: Some(format!("Unexpected inbox status response: {other:?}")),
            },
        };
        self.out.send(WorkerEvent::PhoneHostUpdated {
            refresh_gen,
            view: local_view,
        });

        for peer in &self.sync_peers {
            let target = PhoneHostTarget::Peer {
                endpoint_id: peer.endpoint_id.clone(),
                name: peer.name.clone(),
            };
            let fallback_name = peer.name.clone();
            let Some(sync) = &self.sync else {
                self.out.send(WorkerEvent::PhoneHostUpdated {
                    refresh_gen,
                    view: PhoneHostView {
                        target,
                        host_name: fallback_name,
                        inbox_running: false,
                        public_url: None,
                        tokens: Vec::new(),
                        error: Some("Sync is not running".to_owned()),
                    },
                });
                continue;
            };
            let out = self.out.clone();
            sync.call_peer_inbox(
                peer.endpoint_id.clone(),
                InboxRpcRequest::Status,
                move |res| {
                    let view = match res {
                        Ok(InboxRpcResponse::Status(st)) => PhoneHostView {
                            target,
                            host_name: if st.device_name.is_empty() {
                                fallback_name
                            } else {
                                st.device_name
                            },
                            inbox_running: st.inbox_running,
                            public_url: st.public_url,
                            tokens: st.tokens,
                            error: None,
                        },
                        Ok(InboxRpcResponse::Error { message }) => PhoneHostView {
                            target,
                            host_name: fallback_name,
                            inbox_running: false,
                            public_url: None,
                            tokens: Vec::new(),
                            error: Some(message),
                        },
                        Ok(other) => PhoneHostView {
                            target,
                            host_name: fallback_name,
                            inbox_running: false,
                            public_url: None,
                            tokens: Vec::new(),
                            error: Some(format!("Unexpected inbox status response: {other:?}")),
                        },
                        Err(message) => PhoneHostView {
                            target,
                            host_name: fallback_name,
                            inbox_running: false,
                            public_url: None,
                            tokens: Vec::new(),
                            error: Some(message),
                        },
                    };
                    out.send(WorkerEvent::PhoneHostUpdated { refresh_gen, view });
                },
            );
        }
    }

    pub(super) fn mint_phone_token(
        &mut self,
        action_gen: u64,
        target: PhoneHostTarget,
        name: String,
    ) {
        let request = InboxRpcRequest::CreateToken {
            name,
            read_write: true,
            grant_archive: false,
        };
        match target {
            PhoneHostTarget::Local => {
                let probe = self.local_inbox_probe();
                match handle_local_inbox_rpc(
                    &mut self.store,
                    LOCAL_PHONE_HOST_NAME,
                    request,
                    &probe,
                ) {
                    InboxRpcResponse::Created { token, setup_url } => {
                        self.out.send(WorkerEvent::PhoneTokenCreated {
                            action_gen,
                            target: PhoneHostTarget::Local,
                            host_name: LOCAL_PHONE_HOST_NAME.to_owned(),
                            token,
                            setup_url,
                        });
                    }
                    InboxRpcResponse::Error { message } => {
                        self.out.send(WorkerEvent::PhoneActionError {
                            action_gen,
                            message,
                        });
                    }
                    other => {
                        self.out.send(WorkerEvent::PhoneActionError {
                            action_gen,
                            message: format!("Unexpected token creation response: {other:?}"),
                        });
                    }
                }
            }
            PhoneHostTarget::Peer { endpoint_id, name } => {
                let Some(sync) = &self.sync else {
                    self.out.send(WorkerEvent::PhoneActionError {
                        action_gen,
                        message: "Sync is not running".to_owned(),
                    });
                    return;
                };
                let target = PhoneHostTarget::Peer {
                    endpoint_id: endpoint_id.clone(),
                    name: name.clone(),
                };
                let out = self.out.clone();
                sync.call_peer_inbox(endpoint_id, request, move |res| match res {
                    Ok(InboxRpcResponse::Created { token, setup_url }) => {
                        out.send(WorkerEvent::PhoneTokenCreated {
                            action_gen,
                            target,
                            host_name: name,
                            token,
                            setup_url,
                        });
                    }
                    Ok(InboxRpcResponse::Error { message }) => {
                        out.send(WorkerEvent::PhoneActionError {
                            action_gen,
                            message,
                        });
                    }
                    Ok(other) => {
                        out.send(WorkerEvent::PhoneActionError {
                            action_gen,
                            message: format!("Unexpected token creation response: {other:?}"),
                        });
                    }
                    Err(message) => {
                        out.send(WorkerEvent::PhoneActionError {
                            action_gen,
                            message,
                        });
                    }
                });
            }
        }
    }

    pub(super) fn revoke_phone_token(
        &mut self,
        action_gen: u64,
        target: PhoneHostTarget,
        token_id: String,
    ) {
        let request = InboxRpcRequest::RevokeToken { token_id };
        match target {
            PhoneHostTarget::Local => {
                let probe = (false, None);
                match handle_local_inbox_rpc(
                    &mut self.store,
                    LOCAL_PHONE_HOST_NAME,
                    request,
                    &probe,
                ) {
                    InboxRpcResponse::Revoked { token } => {
                        self.out.send(WorkerEvent::PhoneTokenRevoked {
                            action_gen,
                            target: PhoneHostTarget::Local,
                            token_id: token.id,
                        });
                    }
                    InboxRpcResponse::Error { message } => {
                        self.out.send(WorkerEvent::PhoneActionError {
                            action_gen,
                            message,
                        });
                    }
                    other => {
                        self.out.send(WorkerEvent::PhoneActionError {
                            action_gen,
                            message: format!("Unexpected revoke response: {other:?}"),
                        });
                    }
                }
            }
            PhoneHostTarget::Peer { endpoint_id, name } => {
                let Some(sync) = &self.sync else {
                    self.out.send(WorkerEvent::PhoneActionError {
                        action_gen,
                        message: "Sync is not running".to_owned(),
                    });
                    return;
                };
                let target = PhoneHostTarget::Peer {
                    endpoint_id: endpoint_id.clone(),
                    name,
                };
                let out = self.out.clone();
                sync.call_peer_inbox(endpoint_id, request, move |res| match res {
                    Ok(InboxRpcResponse::Revoked { token }) => {
                        out.send(WorkerEvent::PhoneTokenRevoked {
                            action_gen,
                            target,
                            token_id: token.id,
                        });
                    }
                    Ok(InboxRpcResponse::Error { message }) => {
                        out.send(WorkerEvent::PhoneActionError {
                            action_gen,
                            message,
                        });
                    }
                    Ok(other) => {
                        out.send(WorkerEvent::PhoneActionError {
                            action_gen,
                            message: format!("Unexpected revoke response: {other:?}"),
                        });
                    }
                    Err(message) => {
                        out.send(WorkerEvent::PhoneActionError {
                            action_gen,
                            message,
                        });
                    }
                });
            }
        }
    }
}
