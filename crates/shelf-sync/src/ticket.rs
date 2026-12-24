//! Compact, QR-friendly `shelf://pair?...` pairing tickets for zero-cloud peer authentication.

use std::net::SocketAddr;

use iroh::{EndpointAddr, EndpointId, RelayUrl, TransportAddr};
use serde::{Deserialize, Serialize};

use crate::SyncError;
use crate::endpoint::validate_relay_url_str;

/// Current pairing ticket format version.
pub const PAIRING_TICKET_VERSION: u8 = 1;

/// Maximum direct socket addresses accepted in one pairing ticket.
const MAX_TICKET_ADDRS: usize = 16;
/// Maximum display label bytes in one pairing ticket.
const MAX_TICKET_NAME_BYTES: usize = 128;

/// Authenticated out-of-band pairing ticket exchanged between two user devices.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingTicket {
    pub version: u8,
    pub endpoint_id: EndpointId,
    pub name: String,
    pub addrs: Vec<SocketAddr>,
    pub relay_url: Option<String>,
}

impl PairingTicket {
    /// Creates a new v1 pairing ticket for `endpoint_id`.
    pub fn new(
        endpoint_id: EndpointId,
        name: impl Into<String>,
        addrs: Vec<SocketAddr>,
        relay_url: Option<String>,
    ) -> Result<Self, SyncError> {
        if addrs.is_empty() && relay_url.is_none() {
            return Err(SyncError::InvalidTicket(
                "ticket must include at least one `addr` or custom `relay`".into(),
            ));
        }
        if addrs.len() > MAX_TICKET_ADDRS {
            return Err(SyncError::InvalidTicket(format!(
                "ticket has too many addresses (limit {MAX_TICKET_ADDRS})"
            )));
        }
        if let Some(ref url) = relay_url {
            validate_relay_url_str(url, false)?;
        }
        let cleaned_name = name.into().trim().to_owned();
        if cleaned_name.len() > MAX_TICKET_NAME_BYTES {
            return Err(SyncError::InvalidTicket(format!(
                "ticket name exceeds {MAX_TICKET_NAME_BYTES} bytes"
            )));
        }
        let final_name = if cleaned_name.is_empty() {
            "shelf-peer".to_owned()
        } else {
            cleaned_name
        };
        Ok(Self {
            version: PAIRING_TICKET_VERSION,
            endpoint_id,
            name: final_name,
            addrs,
            relay_url,
        })
    }

    /// Encodes as a pasteable, QR-ready `shelf://pair?v=1&id=...&name=...&addr=...` URI.
    #[must_use]
    pub fn to_uri(&self) -> String {
        let mut out = format!(
            "shelf://pair?v={}&id={}&name={}",
            self.version,
            self.endpoint_id,
            percent_encode(&self.name),
        );
        for addr in &self.addrs {
            out.push_str("&addr=");
            out.push_str(&percent_encode(&addr.to_string()));
        }
        if let Some(ref relay) = self.relay_url {
            out.push_str("&relay=");
            out.push_str(&percent_encode(relay));
        }
        out
    }

    /// Parses and validates a `shelf://pair?...` URI.
    pub fn parse_uri(raw: &str) -> Result<Self, SyncError> {
        let trimmed = raw.trim();
        let query = trimmed
            .strip_prefix("shelf://pair?")
            .ok_or_else(|| SyncError::InvalidTicket("must start with `shelf://pair?`".into()))?;

        let mut version: Option<u8> = None;
        let mut endpoint_id: Option<EndpointId> = None;
        let mut name: Option<String> = None;
        let mut addrs: Vec<SocketAddr> = Vec::new();
        let mut relay_url: Option<String> = None;

        for pair in query.split('&').filter(|p| !p.is_empty()) {
            let (key, val) = pair.split_once('=').ok_or_else(|| {
                SyncError::InvalidTicket(format!("malformed query parameter {pair:?}"))
            })?;
            let decoded = percent_decode(val)?;
            match key {
                "v" => {
                    version =
                        Some(decoded.parse::<u8>().map_err(|_| {
                            SyncError::InvalidTicket("invalid ticket version".into())
                        })?);
                }
                "id" => {
                    let parsed: EndpointId = decoded.parse().map_err(|e| {
                        SyncError::InvalidTicket(format!("invalid endpoint_id: {e}"))
                    })?;
                    endpoint_id = Some(parsed);
                }
                "name" => {
                    name = Some(decoded);
                }
                "addr" => {
                    let addr: SocketAddr = decoded.parse().map_err(|e| {
                        SyncError::InvalidTicket(format!("invalid socket addr {decoded:?}: {e}"))
                    })?;
                    if !addrs.contains(&addr) {
                        if addrs.len() >= MAX_TICKET_ADDRS {
                            return Err(SyncError::InvalidTicket(format!(
                                "ticket exceeds {MAX_TICKET_ADDRS} addresses"
                            )));
                        }
                        addrs.push(addr);
                    }
                }
                "relay" if !decoded.trim().is_empty() => {
                    if relay_url.is_some() {
                        return Err(SyncError::InvalidTicket(
                            "duplicate `relay` parameter in ticket".into(),
                        ));
                    }
                    validate_relay_url_str(&decoded, false)?;
                    relay_url = Some(decoded);
                }
                _ => {}
            }
        }

        let v = version.unwrap_or(PAIRING_TICKET_VERSION);
        if v != PAIRING_TICKET_VERSION {
            return Err(SyncError::InvalidTicket(format!(
                "unsupported ticket version {v}"
            )));
        }
        let endpoint_id =
            endpoint_id.ok_or_else(|| SyncError::InvalidTicket("missing `id` parameter".into()))?;
        if addrs.is_empty() && relay_url.is_none() {
            return Err(SyncError::InvalidTicket(
                "ticket must include at least one `addr` or custom `relay`".into(),
            ));
        }
        Self::new(
            endpoint_id,
            name.unwrap_or_else(|| "shelf-peer".to_owned()),
            addrs,
            relay_url,
        )
    }

    /// Converts this ticket into an Iroh [`EndpointAddr`] for direct/relay QUIC dialling.
    pub fn to_endpoint_addr(&self) -> Result<EndpointAddr, SyncError> {
        endpoint_addr_from_parts(self.endpoint_id, &self.addrs, self.relay_url.as_deref())
    }
}

/// Builds an [`EndpointAddr`] from stored peer fields (`endpoint_id`, direct socket addrs, and
/// optional validated sovereign relay URL).
pub fn endpoint_addr_from_parts(
    endpoint_id: EndpointId,
    addrs: &[SocketAddr],
    relay_url: Option<&str>,
) -> Result<EndpointAddr, SyncError> {
    let mut transport_addrs = Vec::with_capacity(addrs.len() + usize::from(relay_url.is_some()));
    for addr in addrs {
        transport_addrs.push(TransportAddr::Ip(*addr));
    }
    if let Some(raw) = relay_url {
        let parsed: RelayUrl = validate_relay_url_str(raw, false)?;
        transport_addrs.push(TransportAddr::Relay(parsed));
    }
    Ok(EndpointAddr::from_parts(endpoint_id, transport_addrs))
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            out.push('%');
            out.push(char::from(HEX[usize::from(b >> 4)]));
            out.push(char::from(HEX[usize::from(b & 0x0f)]));
        }
    }
    out
}

fn percent_decode(input: &str) -> Result<String, SyncError> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = hex_val(bytes[i + 1])?;
            let lo = hex_val(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out)
        .map_err(|_| SyncError::InvalidTicket("non-UTF-8 percent-encoded parameter".into()))
}

fn hex_val(b: u8) -> Result<u8, SyncError> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(SyncError::InvalidTicket("invalid percent escape".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::SecretKey;

    #[test]
    fn pairing_ticket_uri_round_trips_and_rejects_public_n0_relays() {
        let id = SecretKey::generate().public();
        let addrs = vec![
            "192.168.0.12:47831".parse().unwrap(),
            "100.64.1.2:47831".parse().unwrap(),
        ];
        let ticket = PairingTicket::new(id, "Micheal MacBook", addrs.clone(), None).unwrap();
        let uri = ticket.to_uri();
        assert!(uri.starts_with("shelf://pair?v=1&id="));

        let parsed = PairingTicket::parse_uri(&uri).unwrap();
        assert_eq!(parsed, ticket);
        assert_eq!(parsed.addrs, addrs);

        let bad_uri = format!("{uri}&relay=https%3A%2F%2Fuse1-1.relay.iroh.network");
        assert!(matches!(
            PairingTicket::parse_uri(&bad_uri),
            Err(SyncError::PublicN0RelayForbidden { .. })
        ));
    }
}
