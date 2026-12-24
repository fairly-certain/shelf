//! Pairing needs a person: a ticket only creates a request, and both machines show the same code for
//! it so the person can tell that they are pairing the two machines they think they are.

use std::path::Path;

use iroh::EndpointId;
use serde::Serialize;
use shelf_core::{Clock, hash_bytes};
use shelf_store::{ShelfStore, SyncPeerRecord};

use crate::ticket::PairingTicket;
use crate::{SyncError, load_or_create_secret_key};

/// Without the letters and digits people confuse.
const CODE_ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
/// 60 bits. Shorter codes can be matched by generating keys until one collides.
const CODE_CHARS: usize = 12;

/// A pairing request waiting for a person, with everything an approval screen has to show.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PairingRequest {
    pub endpoint_id: String,
    /// Chosen by whoever made the ticket. Only the code identifies the machine.
    pub name: String,
    pub addrs: Vec<String>,
    /// The other machine shows the same code for this pairing.
    pub code: String,
    pub requested_at_ms: u64,
}

/// The code both machines show for a pairing between the endpoints `a` and `b`, in either order.
#[must_use]
pub fn pairing_code(a: &str, b: &str) -> String {
    let (low, high) = if a <= b { (a, b) } else { (b, a) };
    let digest = hash_bytes(format!("shelf pairing code v1\n{low}\n{high}").as_bytes());
    let mut code = String::with_capacity(CODE_CHARS + 2);
    for (i, byte) in digest.0.iter().take(CODE_CHARS).enumerate() {
        if i > 0 && i.is_multiple_of(4) {
            code.push('-');
        }
        code.push(char::from(CODE_ALPHABET[usize::from(byte & 31)]));
    }
    code
}

/// Whether `typed` is `code`, forgiving case, spacing and look-alike letters.
#[must_use]
pub fn code_matches(typed: &str, code: &str) -> bool {
    let plain = |s: &str| -> String {
        s.chars()
            .filter(char::is_ascii_alphanumeric)
            .map(|c| match c.to_ascii_uppercase() {
                'O' => '0',
                'I' | 'L' => '1',
                other => other,
            })
            .collect()
    };
    plain(typed) == plain(code)
}

/// Records `ticket` as a pairing request. Nothing is sent or accepted until
/// [`ShelfStore::approve_peer`]. For a machine that is already approved this only refreshes its name
/// and addresses.
pub fn request_pairing(
    store: &ShelfStore,
    own_id: EndpointId,
    ticket: &PairingTicket,
    name_override: Option<&str>,
    actor: &str,
    clock: &dyn Clock,
) -> Result<SyncPeerRecord, SyncError> {
    if ticket.endpoint_id == own_id {
        return Err(SyncError::InvalidTicket(
            "cannot pair a device with itself".into(),
        ));
    }
    let name = name_override
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(&ticket.name);
    Ok(store.request_peer(
        &SyncPeerRecord {
            endpoint_id: ticket.endpoint_id.to_string(),
            name: name.to_owned(),
            addrs: ticket.addrs.iter().map(ToString::to_string).collect(),
            relay_url: ticket.relay_url.clone(),
            last_pulled_seq: 0,
            last_pushed_seq: 0,
            last_seen_ms: None,
            created_at_ms: clock.now_unix_ms(),
            revoked: false,
            approved_at_ms: None,
            last_error: None,
        },
        actor,
        clock,
    )?)
}

/// Lists the pairing requests a person still has to decide on. Decide with
/// [`ShelfStore::approve_peer`] or [`ShelfStore::reject_peer`].
pub fn pending_pairings(
    store: &ShelfStore,
    data_dir: &Path,
) -> Result<Vec<PairingRequest>, SyncError> {
    let pending = store.list_pending_peers()?;
    if pending.is_empty() {
        return Ok(Vec::new());
    }
    let own_id = load_or_create_secret_key(data_dir)?.public().to_string();
    Ok(pending
        .into_iter()
        .map(|peer| PairingRequest {
            code: pairing_code(&own_id, &peer.endpoint_id),
            endpoint_id: peer.endpoint_id,
            name: peer.name,
            addrs: peer.addrs,
            requested_at_ms: peer.created_at_ms,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_machines_show_the_same_code_and_typing_it_is_forgiving() {
        let code = pairing_code("aaa", "bbb");
        assert_eq!(code, pairing_code("bbb", "aaa"));
        assert_ne!(code, pairing_code("aaa", "bbc"));
        assert_eq!(code.len(), CODE_CHARS + 2);
        assert!(code_matches(
            &code.to_lowercase().replace('-', " ").replace('0', "o"),
            &code
        ));
        assert!(!code_matches("", &code));
    }
}
