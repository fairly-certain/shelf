//! Error types for Shelf's sovereign E2EE P2P sync layer.

use thiserror::Error;

/// Errors produced during pairing, sovereign Iroh endpoint binding, wire framing, or peer sync.
#[derive(Debug, Error)]
pub enum SyncError {
    #[error("invalid pairing ticket: {0}")]
    InvalidTicket(String),
    #[error(
        "refused public n0 relay host {host:?}: configure an operator-owned relay or disable relays"
    )]
    PublicN0RelayForbidden { host: String },
    #[error("invalid relay URL {url:?}: {message}")]
    InvalidRelayUrl { url: String, message: String },
    #[error("sovereign Iroh endpoint error: {0}")]
    Endpoint(String),
    #[error("peer {peer_id} is not paired, not approved, or has been revoked")]
    UnauthorizedPeer { peer_id: String },
    #[error("peer connection failed: {0}")]
    Connection(String),
    #[error("sync wire protocol error: {0}")]
    Wire(String),
    #[error("{peer} runs a different version of Shelf. Update Shelf on both machines")]
    VersionMismatch { peer: String },
    #[error("{peer} has not approved this machine yet. Approve the pairing there")]
    NotApproved { peer: String },
    #[error("content did not match its hash {expected}")]
    Integrity { expected: String },
    #[error("store error: {0}")]
    Store(#[from] shelf_store::StoreError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}
