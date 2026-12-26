//! Authenticated peer-to-peer RPC for querying and provisioning a paired host's `shelf inbox`
//! endpoint and revocable phone bearer tokens over `shelf-sync` QUIC streams.

use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use shelf_core::SystemClock;
use shelf_store::{
    InboxCapability, InboxTokenRecord, InboxTokenScope, RevokeInboxOutcome, ShelfStore,
    validate_token_name,
};

/// Maximum incoming frame size accepted for an [`InboxRpcResponse`] (`64 KiB`).
pub(crate) const INBOX_RPC_MAX_FRAME_BYTES: usize = 64 * 1024;

/// Callback returning `(inbox_running, public_url)` for a host handling [`InboxRpcRequest`].
///
/// Injectable on [`crate::SyncNodeConfig`] so tests run deterministically without probing real
/// ports or invoking `tailscale`.
pub type InboxProbeCallback = Arc<dyn Fn(&ShelfStore) -> (bool, Option<String>) + Send + Sync>;

/// Request sent from a paired desktop to a host node over an authenticated `shelf-sync` stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum InboxRpcRequest {
    Status,
    CreateToken {
        name: String,
        read_write: bool,
        grant_archive: bool,
    },
    RevokeToken {
        token_id: String,
    },
}

/// Public summary of a single inbox token (never carries the plaintext token or BLAKE3 digest).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxTokenSummary {
    pub id: String,
    pub name: String,
    pub scope: String,
    pub created_at_ms: i64,
    pub revoked_at_ms: Option<i64>,
    pub max_age_secs: Option<u64>,
}

impl From<&InboxTokenRecord> for InboxTokenSummary {
    fn from(record: &InboxTokenRecord) -> Self {
        Self {
            id: record.id.clone(),
            name: record.name.clone(),
            scope: record.scope.as_str().to_owned(),
            created_at_ms: i64::try_from(record.created_at_ms).unwrap_or(i64::MAX),
            revoked_at_ms: record
                .revoked_at_ms
                .map(|ms| i64::try_from(ms).unwrap_or(i64::MAX)),
            max_age_secs: record.effective_max_age_secs(),
        }
    }
}

/// Host readiness snapshot and active phone tokens returned for [`InboxRpcRequest::Status`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxHostStatus {
    pub device_name: String,
    pub inbox_running: bool,
    pub public_url: Option<String>,
    pub tokens: Vec<InboxTokenSummary>,
}

/// Response returned by a host node for an [`InboxRpcRequest`].
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum InboxRpcResponse {
    Status(InboxHostStatus),
    Created {
        token: InboxTokenSummary,
        setup_url: String,
    },
    Revoked {
        token: InboxTokenSummary,
    },
    Error {
        message: String,
    },
}

impl fmt::Debug for InboxRpcResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Status(status) => f.debug_tuple("Status").field(status).finish(),
            Self::Created { token, .. } => f
                .debug_struct("Created")
                .field("token", token)
                .field("setup_url", &"[REDACTED]")
                .finish(),
            Self::Revoked { token } => f.debug_struct("Revoked").field("token", token).finish(),
            Self::Error { message } => f.debug_struct("Error").field("message", message).finish(),
        }
    }
}

/// Executes an [`InboxRpcRequest`] locally against `store` using a pre-computed host probe.
///
/// `CreateToken` checks `probe` before writing anything to SQLite so unready hosts never mint
/// orphaned tokens. Never logs or formats raw tokens.
pub fn handle_local_inbox_rpc(
    store: &mut ShelfStore,
    device_name: &str,
    request: InboxRpcRequest,
    probe: &(bool, Option<String>),
) -> InboxRpcResponse {
    match request {
        InboxRpcRequest::Status => {
            let tokens = match store.list_inbox_tokens(false) {
                Ok(records) => records.iter().map(InboxTokenSummary::from).collect(),
                Err(err) => {
                    return InboxRpcResponse::Error {
                        message: format!("failed to list inbox tokens: {err}"),
                    };
                }
            };
            InboxRpcResponse::Status(InboxHostStatus {
                device_name: device_name.to_owned(),
                inbox_running: probe.0,
                public_url: probe.1.clone(),
                tokens,
            })
        }
        InboxRpcRequest::CreateToken {
            name,
            read_write,
            grant_archive,
        } => {
            let clean_name = match validate_token_name(&name) {
                Ok(n) => n,
                Err(message) => return InboxRpcResponse::Error { message },
            };
            let (inbox_running, ref maybe_url) = *probe;
            if !inbox_running {
                return InboxRpcResponse::Error {
                    message: "shelf inbox is not running on the host".to_owned(),
                };
            }
            let Some(public_url) = maybe_url else {
                return InboxRpcResponse::Error {
                    message: "no HTTPS public URL is configured on the host".to_owned(),
                };
            };
            let scope = if read_write {
                InboxTokenScope::ReadWrite
            } else {
                InboxTokenScope::WriteOnly
            };
            let capabilities = if grant_archive {
                let mut caps = scope.default_capabilities();
                caps.push(InboxCapability::ArchiveRead);
                caps.sort();
                caps.dedup();
                Some(caps)
            } else {
                None
            };
            let created = match store.create_inbox_token_with_options(
                &clean_name,
                scope,
                capabilities,
                None,
                &SystemClock,
            ) {
                Ok(c) => c,
                Err(err) => {
                    return InboxRpcResponse::Error {
                        message: format!("failed to create inbox token: {err}"),
                    };
                }
            };
            let setup_url = format!(
                "{}/#token={}",
                public_url.trim_end_matches('/'),
                created.token
            );
            InboxRpcResponse::Created {
                token: InboxTokenSummary::from(&created.record),
                setup_url,
            }
        }
        InboxRpcRequest::RevokeToken { token_id } => {
            match store.revoke_inbox_token(&token_id, &SystemClock) {
                Ok(RevokeInboxOutcome::Revoked(record)) => InboxRpcResponse::Revoked {
                    token: InboxTokenSummary::from(&record),
                },
                Ok(RevokeInboxOutcome::NotFound) => InboxRpcResponse::Error {
                    message: format!("no active inbox token matches {token_id:?}"),
                },
                Ok(RevokeInboxOutcome::Ambiguous(records)) => {
                    let ids: Vec<String> = records
                        .into_iter()
                        .map(|r| format!("{} ({})", r.id, r.scope))
                        .collect();
                    InboxRpcResponse::Error {
                        message: format!(
                            "multiple active tokens share that name; pass an explicit ID: {}",
                            ids.join(", ")
                        ),
                    }
                }
                Err(err) => InboxRpcResponse::Error {
                    message: format!("failed to revoke inbox token: {err}"),
                },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use shelf_store::{DEFAULT_INBOX_MAX_AGE_SECS, ShelfStore, StoreConfig};

    use super::*;
    use crate::{SyncNode, SyncNodeConfig, device_id_for_data_dir, request_pairing};

    struct PeerHost {
        dir: tempfile::TempDir,
        device: shelf_protocol::DeviceId,
        node: SyncNode,
    }

    impl PeerHost {
        async fn start(name: &str, probe: Option<InboxProbeCallback>) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let device = device_id_for_data_dir(dir.path()).unwrap();
            let mut cfg = SyncNodeConfig::loopback(dir.path().to_path_buf(), device.clone(), name);
            cfg.inbox_probe = probe;
            let node = SyncNode::start(cfg).await.unwrap();
            Self { dir, device, node }
        }

        fn store(&self) -> ShelfStore {
            ShelfStore::open(
                &StoreConfig::new(self.dir.path().to_path_buf()),
                self.device.clone(),
            )
            .unwrap()
        }

        fn id(&self) -> String {
            self.node.endpoint_id().to_string()
        }

        fn pair_with(&self, other: &Self) {
            let ticket_other = other.node.pairing_ticket(None, &[]).unwrap();
            let ticket_self = self.node.pairing_ticket(None, &[]).unwrap();
            request_pairing(
                &self.store(),
                self.node.endpoint_id(),
                &ticket_other,
                None,
                "test",
                &SystemClock,
            )
            .unwrap();
            request_pairing(
                &other.store(),
                other.node.endpoint_id(),
                &ticket_self,
                None,
                "test",
                &SystemClock,
            )
            .unwrap();
            assert!(
                self.store()
                    .approve_peer(&other.id(), "person", &SystemClock)
                    .unwrap()
            );
            assert!(
                other
                    .store()
                    .approve_peer(&self.id(), "person", &SystemClock)
                    .unwrap()
            );
        }

        async fn shutdown(self) {
            self.node.shutdown().await;
        }
    }

    #[tokio::test]
    async fn paired_peer_inbox_rpc_status_create_and_revoke() {
        let running = Arc::new(AtomicBool::new(true));
        let has_url = Arc::new(AtomicBool::new(true));
        let running_cb = Arc::clone(&running);
        let url_cb = Arc::clone(&has_url);
        let probe: InboxProbeCallback = Arc::new(move |_| {
            let url = url_cb
                .load(Ordering::Acquire)
                .then(|| "https://shelf-host.example.ts.net:8445".to_owned());
            (running_cb.load(Ordering::Acquire), url)
        });

        let desktop = PeerHost::start("desktop", None).await;
        let host = PeerHost::start("home-linux", Some(probe)).await;
        desktop.pair_with(&host);

        // 1. Status returns host name, probe state, and empty active token list.
        let status = desktop
            .node
            .call_peer_inbox(&host.id(), InboxRpcRequest::Status)
            .await
            .unwrap();
        assert_eq!(
            status,
            InboxRpcResponse::Status(InboxHostStatus {
                device_name: "home-linux".to_owned(),
                inbox_running: true,
                public_url: Some("https://shelf-host.example.ts.net:8445".to_owned()),
                tokens: Vec::new(),
            })
        );

        // 2. CreateToken commits token hash on host and returns verifiable setup_url.
        let created = desktop
            .node
            .call_peer_inbox(
                &host.id(),
                InboxRpcRequest::CreateToken {
                    name: "My Phone".to_owned(),
                    read_write: true,
                    grant_archive: false,
                },
            )
            .await
            .unwrap();
        let (token_summary, setup_url) = match created {
            InboxRpcResponse::Created { token, setup_url } => (token, setup_url),
            other => panic!("expected Created, got {other:?}"),
        };
        assert_eq!(token_summary.name, "My Phone");
        assert_eq!(token_summary.scope, "read-write");
        assert_eq!(token_summary.max_age_secs, Some(DEFAULT_INBOX_MAX_AGE_SECS));
        assert!(token_summary.revoked_at_ms.is_none());
        let raw_token = setup_url
            .strip_prefix("https://shelf-host.example.ts.net:8445/#token=")
            .expect("setup_url must start with host HTTPS URL and #token=");
        let verified = host.store().verify_inbox_token(raw_token).unwrap();
        assert_eq!(
            verified.as_ref().map(|r| r.id.as_str()),
            Some(token_summary.id.as_str())
        );

        // Status now includes the active token.
        let status_after = desktop
            .node
            .call_peer_inbox(&host.id(), InboxRpcRequest::Status)
            .await
            .unwrap();
        match status_after {
            InboxRpcResponse::Status(st) => {
                assert_eq!(st.tokens.len(), 1);
                assert_eq!(st.tokens[0].id, token_summary.id);
            }
            other => panic!("expected Status, got {other:?}"),
        }

        // 3. RevokeToken revokes immediately so verify_inbox_token returns None.
        let revoked = desktop
            .node
            .call_peer_inbox(
                &host.id(),
                InboxRpcRequest::RevokeToken {
                    token_id: token_summary.id.clone(),
                },
            )
            .await
            .unwrap();
        match revoked {
            InboxRpcResponse::Revoked { token } => {
                assert_eq!(token.id, token_summary.id);
                assert!(token.revoked_at_ms.is_some());
            }
            other => panic!("expected Revoked, got {other:?}"),
        }
        assert!(
            host.store()
                .verify_inbox_token(raw_token)
                .unwrap()
                .is_none()
        );

        // 4. CreateToken fails cleanly without writing any token when inbox is stopped or URL missing.
        running.store(false, Ordering::Release);
        let err_stopped = desktop
            .node
            .call_peer_inbox(
                &host.id(),
                InboxRpcRequest::CreateToken {
                    name: "Blocked Stopped".to_owned(),
                    read_write: false,
                    grant_archive: false,
                },
            )
            .await
            .unwrap();
        assert!(matches!(err_stopped, InboxRpcResponse::Error { .. }));
        assert!(host.store().list_inbox_tokens(false).unwrap().is_empty());

        running.store(true, Ordering::Release);
        has_url.store(false, Ordering::Release);
        let err_no_url = desktop
            .node
            .call_peer_inbox(
                &host.id(),
                InboxRpcRequest::CreateToken {
                    name: "Blocked No URL".to_owned(),
                    read_write: false,
                    grant_archive: false,
                },
            )
            .await
            .unwrap();
        assert!(matches!(err_no_url, InboxRpcResponse::Error { .. }));
        assert!(host.store().list_inbox_tokens(false).unwrap().is_empty());

        desktop.shutdown().await;
        host.shutdown().await;
    }

    #[tokio::test]
    async fn unpaired_peer_inbox_rpc_is_rejected() {
        let probe: InboxProbeCallback = Arc::new(|_| {
            (
                true,
                Some("https://shelf-host.example.ts.net:8445".to_owned()),
            )
        });
        let stranger = PeerHost::start("stranger", None).await;
        let host = PeerHost::start("home-linux", Some(probe)).await;

        // Stranger adds host locally, but host never approved stranger.
        let ticket = host.node.pairing_ticket(None, &[]).unwrap();
        request_pairing(
            &stranger.store(),
            stranger.node.endpoint_id(),
            &ticket,
            None,
            "test",
            &SystemClock,
        )
        .unwrap();
        assert!(
            stranger
                .store()
                .approve_peer(&host.id(), "person", &SystemClock)
                .unwrap()
        );

        let err = stranger
            .node
            .call_peer_inbox(&host.id(), InboxRpcRequest::Status)
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                crate::SyncError::NotApproved { .. }
                    | crate::SyncError::UnauthorizedPeer { .. }
                    | crate::SyncError::Connection(_)
                    | crate::SyncError::Wire(_)
            ),
            "unexpected error for unpaired peer: {err:?}"
        );

        stranger.shutdown().await;
        host.shutdown().await;
    }

    #[test]
    fn inbox_rpc_response_debug_redacts_setup_url() {
        let resp = InboxRpcResponse::Created {
            token: InboxTokenSummary {
                id: "tok_001122334455".to_owned(),
                name: "Phone".to_owned(),
                scope: "read-write".to_owned(),
                created_at_ms: 1_700_000_000_000,
                revoked_at_ms: None,
                max_age_secs: Some(86_400),
            },
            setup_url: "https://shelf-host.example.ts.net/#token=demo_secret_value".to_owned(),
        };
        let dbg = format!("{resp:?}");
        assert!(!dbg.contains("demo_secret_value"));
        assert!(dbg.contains("[REDACTED]"));
    }

    #[tokio::test]
    async fn inbox_rpc_preserves_warm_sync_session_on_success_and_rejection() {
        let probe: InboxProbeCallback = Arc::new(|_| {
            (
                true,
                Some("https://shelf-host.example.ts.net:8445".to_owned()),
            )
        });
        let desktop = PeerHost::start("desktop", None).await;
        let host = PeerHost::start("home-linux", Some(probe)).await;
        desktop.pair_with(&host);

        // Warm up the pooled clip-sync connection.
        desktop.node.sync_now(Some(&host.id())).await.unwrap();
        let warm_id = desktop
            .node
            .pooled_conn_stable_id(host.node.endpoint_id())
            .expect("sync_now must leave a warm pooled connection");

        // Successful inbox RPC must not replace or evict the pooled clip-sync connection.
        let status = desktop
            .node
            .call_peer_inbox(&host.id(), InboxRpcRequest::Status)
            .await
            .unwrap();
        assert!(matches!(status, InboxRpcResponse::Status(_)));
        assert_eq!(
            desktop.node.pooled_conn_stable_id(host.node.endpoint_id()),
            Some(warm_id)
        );

        // Inbox RPC error response must not evict the pooled clip-sync connection either.
        let rejected = desktop
            .node
            .call_peer_inbox(
                &host.id(),
                InboxRpcRequest::RevokeToken {
                    token_id: "tok_does_not_exist".to_owned(),
                },
            )
            .await
            .unwrap();
        assert!(matches!(rejected, InboxRpcResponse::Error { .. }));
        assert_eq!(
            desktop.node.pooled_conn_stable_id(host.node.endpoint_id()),
            Some(warm_id)
        );

        // Follow-up clip sync still reuses the exact same warm connection.
        desktop.node.sync_now(Some(&host.id())).await.unwrap();
        assert_eq!(
            desktop.node.pooled_conn_stable_id(host.node.endpoint_id()),
            Some(warm_id)
        );

        desktop.shutdown().await;
        host.shutdown().await;
    }

    #[tokio::test]
    async fn create_token_does_not_retry_and_older_peer_errors_are_friendly() {
        use std::sync::atomic::AtomicUsize;

        use iroh::SecretKey;
        use shelf_store::SyncPeerRecord;

        use crate::endpoint::{APP_ERR_PROTOCOL, EndpointOptions, bind_sovereign_endpoint};
        use crate::engine::call_peer_inbox_direct;
        use crate::wire::{SyncFrame, read_frame, write_frame};

        #[derive(Clone, Copy)]
        enum MockBehavior {
            DropAfterRead,
            OlderPeerErrorFrame,
            OlderPeerProtocolClose,
        }

        async fn run_mock_case(behavior: MockBehavior) {
            let attempts = Arc::new(AtomicUsize::new(0));
            let attempts_srv = Arc::clone(&attempts);

            let client_ep = bind_sovereign_endpoint(EndpointOptions::loopback(
                SecretKey::from_bytes(&[1u8; 32]),
            ))
            .await
            .unwrap();
            let server_ep = bind_sovereign_endpoint(EndpointOptions::loopback(
                SecretKey::from_bytes(&[2u8; 32]),
            ))
            .await
            .unwrap();
            let server_addr = server_ep.bound_sockets()[0];
            let peer = SyncPeerRecord {
                endpoint_id: server_ep.id().to_string(),
                name: "old-host".to_owned(),
                addrs: vec![server_addr.to_string()],
                relay_url: None,
                last_pulled_seq: 0,
                last_pushed_seq: 0,
                last_seen_ms: None,
                created_at_ms: 0,
                revoked: false,
                approved_at_ms: Some(1),
                last_error: None,
            };

            let srv = tokio::spawn({
                let server_ep = server_ep.clone();
                async move {
                    while let Some(inc) = server_ep.accept().await {
                        let Ok(conn) = inc.await else {
                            continue;
                        };
                        let Ok((mut send, mut recv)) = conn.accept_bi().await else {
                            continue;
                        };
                        let frame = read_frame(&mut recv, INBOX_RPC_MAX_FRAME_BYTES).await;
                        if matches!(frame, Ok(Some(SyncFrame::InboxRequest(_)))) {
                            attempts_srv.fetch_add(1, Ordering::SeqCst);
                        }
                        match behavior {
                            MockBehavior::DropAfterRead => {
                                conn.close(0u32.into(), b"dropped");
                            }
                            MockBehavior::OlderPeerErrorFrame => {
                                drop(
                                    write_frame(
                                        &mut send,
                                        &SyncFrame::Error {
                                            message: "decode failed: unknown variant".to_owned(),
                                        },
                                    )
                                    .await,
                                );
                                drop(send.finish());
                                drop(
                                    tokio::time::timeout(
                                        std::time::Duration::from_secs(1),
                                        send.stopped(),
                                    )
                                    .await,
                                );
                                conn.close(APP_ERR_PROTOCOL, b"protocol error");
                            }
                            MockBehavior::OlderPeerProtocolClose => {
                                conn.close(APP_ERR_PROTOCOL, b"protocol error");
                            }
                        }
                        break;
                    }
                }
            });

            let err = call_peer_inbox_direct(
                &client_ep,
                &peer,
                InboxRpcRequest::CreateToken {
                    name: "OnePlus".to_owned(),
                    read_write: true,
                    grant_archive: false,
                },
            )
            .await
            .unwrap_err();

            assert_eq!(
                attempts.load(Ordering::SeqCst),
                1,
                "CreateToken must never retry after sending"
            );
            match behavior {
                MockBehavior::DropAfterRead => {
                    assert!(matches!(err, crate::SyncError::Wire(_)), "got {err:?}");
                }
                MockBehavior::OlderPeerErrorFrame | MockBehavior::OlderPeerProtocolClose => {
                    let msg = err.to_string();
                    assert!(
                        msg.contains("older version of Shelf"),
                        "expected friendly older-peer error, got: {msg}"
                    );
                }
            }

            srv.abort();
            drop(srv.await);
            client_ep.close().await;
            server_ep.close().await;
        }

        run_mock_case(MockBehavior::DropAfterRead).await;
        run_mock_case(MockBehavior::OlderPeerErrorFrame).await;
        run_mock_case(MockBehavior::OlderPeerProtocolClose).await;
    }
}
