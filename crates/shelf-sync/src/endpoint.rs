//! Sovereign `iroh 1.6` endpoint builder enforcing Fairly Certain's crypto and zero-n0 invariants:
//! - strictly `Builder::empty()` (never `presets::N0`),
//! - zero public n0 relays or DNS discovery (`clear_address_lookup`),
//! - `PortmapperConfig::Disabled`,
//! - hybrid post-quantum `X25519MLKEM768` preferred first (`aws-lc-rs`, zero `ring`),
//! - TLS 1.3 only with 0-RTT disabled (`max_tls_tickets(0)`).

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use iroh::endpoint::{
    Builder, Endpoint, NetReportConfig, PortmapperConfig, QuicTransportConfig, VarInt,
};
use iroh::{RelayMap, RelayMode, RelayUrl, SecretKey};
use rustls::crypto::CryptoProvider;
use rustls::crypto::aws_lc_rs::{self, kx_group};

use crate::SyncError;

/// ALPN for Shelf's peer-to-peer E2EE clipboard sync protocol. Versions are told apart in `Hello`, so
/// that a peer on another one hears why.
pub const ALPN_SHELF_SYNC: &[u8] = b"shelf-sync/1";

/// Application error code closing connections from unpaired or revoked endpoints.
pub const APP_ERR_UNAUTHORIZED: VarInt = VarInt::from_u32(403);
/// Application error code closing rejected 0-RTT streams.
pub const APP_ERR_ZERO_RTT_REJECTED: VarInt = VarInt::from_u32(425);
/// Application error code closing malformed streams.
pub const APP_ERR_PROTOCOL: VarInt = VarInt::from_u32(400);

const FORBIDDEN_PUBLIC_N0_SUFFIXES: &[&str] = &[
    "relay.iroh.network",
    "iroh.network",
    "iroh.link",
    "n0.computer",
];

/// Relay configuration for Shelf sync endpoints.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum RelayPolicy {
    /// Direct LAN / Tailscale UDP only; zero relay servers configured.
    #[default]
    Disabled,
    /// Operator-owned sovereign relay URL(s) (public n0 relay domains refused).
    Custom(Vec<String>),
}

/// Endpoint binding options for a Shelf sync node.
#[derive(Clone)]
pub struct EndpointOptions {
    pub secret_key: SecretKey,
    pub bind_addrs: Vec<SocketAddr>,
    pub relay_policy: RelayPolicy,
    pub keep_alive: Option<Duration>,
}

impl std::fmt::Debug for EndpointOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EndpointOptions")
            .field("endpoint_id", &self.secret_key.public().to_string())
            .field("bind_addrs", &self.bind_addrs)
            .field("relay_policy", &self.relay_policy)
            .finish()
    }
}

impl EndpointOptions {
    /// Default LAN/Tailscale listener options targeting UDP `0.0.0.0:port`.
    #[must_use]
    pub fn listen_udp(secret_key: SecretKey, port: u16) -> Self {
        Self {
            secret_key,
            bind_addrs: vec![SocketAddr::from((Ipv4Addr::UNSPECIFIED, port))],
            relay_policy: RelayPolicy::Disabled,
            keep_alive: Some(Duration::from_secs(15)),
        }
    }

    /// Loopback-only options (`127.0.0.1:0`) for deterministic local integration tests.
    #[must_use]
    pub fn loopback(secret_key: SecretKey) -> Self {
        Self {
            secret_key,
            bind_addrs: vec![SocketAddr::from((Ipv4Addr::LOCALHOST, 0))],
            relay_policy: RelayPolicy::Disabled,
            keep_alive: Some(Duration::from_secs(5)),
        }
    }
}

/// Returns `true` when `host` belongs to public n0 infrastructure refused under sovereign policy.
#[must_use]
pub fn is_public_n0_domain(host: &str) -> bool {
    let normalized = host.trim().trim_end_matches('.').to_ascii_lowercase();
    FORBIDDEN_PUBLIC_N0_SUFFIXES.iter().any(|suffix| {
        normalized == *suffix
            || normalized
                .strip_suffix(suffix)
                .is_some_and(|prefix| prefix.ends_with('.'))
    })
}

/// Validates a custom relay URL, refusing non-HTTPS URLs (unless loopback test override) and
/// refusing all public n0 domains fail-closed.
pub fn validate_relay_url_str(
    raw: &str,
    allow_insecure_loopback: bool,
) -> Result<RelayUrl, SyncError> {
    let url: RelayUrl = raw.parse().map_err(|e| SyncError::InvalidRelayUrl {
        url: raw.to_owned(),
        message: format!("{e}"),
    })?;
    let host = url.host_str().ok_or_else(|| SyncError::InvalidRelayUrl {
        url: raw.to_owned(),
        message: "relay URL must include a host".into(),
    })?;
    let is_loopback = host.eq_ignore_ascii_case("localhost")
        || host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    match url.scheme() {
        "https" => {}
        "http" if allow_insecure_loopback && is_loopback => {}
        other => {
            return Err(SyncError::InvalidRelayUrl {
                url: raw.to_owned(),
                message: format!("relay URL must use https (got {other:?})"),
            });
        }
    }
    if is_public_n0_domain(host) {
        return Err(SyncError::PublicN0RelayForbidden {
            host: host.to_owned(),
        });
    }
    Ok(url)
}

/// Builds the `aws-lc-rs` [`CryptoProvider`] preferring hybrid PQ **`X25519MLKEM768`** first.
#[must_use]
pub fn pq_crypto_provider() -> Arc<CryptoProvider> {
    let mut provider = aws_lc_rs::default_provider();
    provider.kx_groups = vec![
        kx_group::X25519MLKEM768,
        kx_group::X25519,
        kx_group::SECP256R1,
        kx_group::SECP384R1,
    ];
    Arc::new(provider)
}

/// Binds a sovereign `iroh 1.6` [`Endpoint`] directly from [`Builder::empty`].
pub async fn bind_sovereign_endpoint(opts: EndpointOptions) -> Result<Endpoint, SyncError> {
    let relay_mode = match &opts.relay_policy {
        RelayPolicy::Disabled => RelayMode::Disabled,
        RelayPolicy::Custom(urls) => {
            if urls.is_empty() {
                RelayMode::Disabled
            } else {
                let mut parsed = Vec::with_capacity(urls.len());
                for u in urls {
                    parsed.push(validate_relay_url_str(u, false)?);
                }
                RelayMode::Custom(RelayMap::from_iter(parsed))
            }
        }
    };
    let has_custom_relay = matches!(relay_mode, RelayMode::Custom(_));

    let mut transport = QuicTransportConfig::builder()
        .max_concurrent_bidi_streams(VarInt::from_u32(16))
        .max_concurrent_uni_streams(VarInt::from_u32(0));
    if let Ok(idle) = Duration::from_secs(30).try_into() {
        transport = transport.max_idle_timeout(Some(idle));
    }
    if let Some(ka) = opts.keep_alive {
        transport = transport.keep_alive_interval(ka);
    }

    let mut net_report = NetReportConfig::default();
    net_report.captive_portal_check = false;
    net_report.https_probes = has_custom_relay;

    let mut builder = Builder::empty()
        .clear_address_lookup()
        .portmapper_config(PortmapperConfig::Disabled)
        .net_report_config(net_report)
        .max_tls_tickets(0)
        .crypto_provider(pq_crypto_provider())
        .relay_mode(relay_mode)
        .transport_config(transport.build())
        .alpns(vec![ALPN_SHELF_SYNC.to_vec()])
        .secret_key(opts.secret_key);

    if !opts.bind_addrs.is_empty() {
        builder = builder.clear_ip_transports();
        for addr in opts.bind_addrs {
            builder = builder
                .bind_addr(addr)
                .map_err(|e| SyncError::Endpoint(format!("bind_addr {addr}: {e}")))?;
        }
    }

    builder
        .bind()
        .await
        .map_err(|e| SyncError::Endpoint(e.to_string()))
}
