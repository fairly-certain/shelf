//! Sovereign end-to-end encrypted P2P clipboard sync over `iroh 1.6` for Shelf.
//!
//! - Zero third-party cloud accounts, zero public `n0` relay/discovery presets.
//! - Mutual Ed25519 endpoint authentication with fail-closed peer allowlisting.
//! - Hybrid post-quantum TLS 1.3 (`X25519MLKEM768` preferred first via `aws-lc-rs`, zero 0-RTT).
//! - Pairing that waits for a person on each machine ([`pairing`]).
//! - Text and anything up to 1 MiB crosses by itself. Larger content and copied files are fetched on
//!   request in resumable, BLAKE3-verified chunks (`fetch`).
//! - Strict `is_local_only` isolation on both egress and ingress.

#![forbid(unsafe_code)]

mod budget;
pub mod endpoint;
pub mod engine;
pub mod error;
mod fetch;
pub mod identity;
pub mod node;
pub mod pairing;
pub mod ticket;
pub mod wire;

pub use endpoint::{ALPN_SHELF_SYNC, EndpointOptions, RelayPolicy, is_public_n0_domain};
pub use engine::{FetchCallback, MutationCallback, PeerSyncReport, SyncContext};
pub use error::SyncError;
pub use identity::{
    DEFAULT_SYNC_PORT, SYNC_IDENTITY_FILENAME, default_device_label, detect_direct_addrs,
    device_id_for_data_dir, identity_key_path, load_or_create_secret_key,
};
pub use node::{SyncNode, SyncNodeConfig};
pub use pairing::{PairingRequest, code_matches, pairing_code, pending_pairings, request_pairing};
pub use ticket::{PAIRING_TICKET_VERSION, PairingTicket};
pub use wire::{EAGER_MAX_BYTES, WIRE_PROTOCOL_VERSION};

/// Left only for `shelf-desktop/src/worker.rs`, whose calls to `SyncBridge::fetch_blob` pass it.
/// Delete both once preview and paste use `SyncBridge::start_fetch`.
pub const MAX_FETCH_BLOB_BYTES: u64 = 0;

#[cfg(test)]
mod convergence;
#[cfg(test)]
mod tests;
