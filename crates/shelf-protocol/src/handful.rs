//! Immutable ordered multi-artefact bundle (`Handful`, E5b).
//!
//! A Handful is stored as a normal clip carrying two representations:
//! - [`HANDFUL_UTI`] (`application/vnd.shelf.handful+json`, non-textual so generic pasteboard
//!   readers never paste raw manifest JSON over plain text)
//! - `public.utf8-plain-text` (clean human-readable structural summary listing member roles/kinds
//!   and short IDs so pasting into chat or an editor works without leaking member content previews
//!   into SQLite/FTS5)

use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::ItemId;

mod item_id_uuid {
    use super::*;

    pub(super) fn serialize<S: Serializer>(id: &ItemId, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&id.to_uuid_string())
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<ItemId, D::Error> {
        let s = String::deserialize(deserializer)?;
        ItemId::from_str(&s).map_err(serde::de::Error::custom)
    }
}

/// Maximum members permitted in a single Handful bundle.
pub const MAX_HANDFUL_MEMBERS: usize = 16;

/// Maximum UTF-8 byte length of a Handful member role tag.
pub const MAX_HANDFUL_ROLE_LEN: usize = 32;

/// Current Handful manifest schema version.
pub const HANDFUL_SCHEMA_VERSION: u32 = 1;

/// One ordered member reference inside a [`HandfulManifest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandfulMember {
    /// Full UUID of the referenced clip (serialised as a standard hyphenated UUID string).
    #[serde(with = "item_id_uuid")]
    pub item_id: ItemId,
    /// Optional semantic role (for example `voice_note`, `screenshot`, `log`, `diff`, `url`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
}

/// Immutable ordered multi-artefact bundle manifest persisted in [`crate::formats::HANDFUL_UTI`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandfulManifest {
    /// Manifest schema version (currently [`HANDFUL_SCHEMA_VERSION`] = `1`).
    pub version: u32,
    /// Optional bundle title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Ordered list of distinct member clips (1..=[`MAX_HANDFUL_MEMBERS`]).
    pub members: Vec<HandfulMember>,
}

/// Validates and normalises an optional Handful role tag (`[a-z0-9_-]{1,32}`).
pub fn validate_handful_role(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() || trimmed.len() > MAX_HANDFUL_ROLE_LEN {
        return Err(format!(
            "handful role must be 1..={MAX_HANDFUL_ROLE_LEN} ASCII letters, digits, '-' or '_'"
        ));
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
    {
        return Err(format!(
            "invalid handful role {raw:?}: only [a-z0-9_-] are permitted"
        ));
    }
    Ok(trimmed)
}

impl HandfulManifest {
    /// Constructs and validates a new immutable Handful manifest.
    pub fn new(title: Option<String>, members: Vec<HandfulMember>) -> Result<Self, String> {
        if members.is_empty() {
            return Err("handful must contain at least one member clip".to_owned());
        }
        if members.len() > MAX_HANDFUL_MEMBERS {
            return Err(format!(
                "handful exceeds maximum of {MAX_HANDFUL_MEMBERS} members"
            ));
        }
        let mut seen = std::collections::BTreeSet::new();
        let mut cleaned = Vec::with_capacity(members.len());
        for member in members {
            if !seen.insert(member.item_id) {
                return Err(format!(
                    "duplicate member clip {} in handful",
                    member.item_id
                ));
            }
            let role = member
                .role
                .as_deref()
                .map(validate_handful_role)
                .transpose()?;
            cleaned.push(HandfulMember {
                item_id: member.item_id,
                role,
            });
        }
        let clean_title = title.map(|t| t.trim().to_owned()).filter(|t| !t.is_empty());
        Ok(Self {
            version: HANDFUL_SCHEMA_VERSION,
            title: clean_title,
            members: cleaned,
        })
    }

    /// Parses and validates a Handful manifest from JSON bytes.
    pub fn from_json_bytes(bytes: &[u8]) -> Result<Self, String> {
        let parsed: Self =
            serde_json::from_slice(bytes).map_err(|e| format!("invalid handful manifest: {e}"))?;
        if parsed.version != HANDFUL_SCHEMA_VERSION {
            return Err(format!(
                "unsupported handful schema version {}",
                parsed.version
            ));
        }
        Self::new(parsed.title, parsed.members)
    }

    /// Serialises this manifest to canonical JSON bytes.
    pub fn to_json_bytes(&self) -> Result<Vec<u8>, serde_json::Error> {
        serde_json::to_vec(self)
    }
}

/// Summary descriptor for one member used when formatting a human-readable plain-text manifest.
#[derive(Debug, Clone, Copy)]
pub struct HandfulPlainSummary<'a> {
    pub short_id: &'a str,
    pub role: Option<&'a str>,
    pub kind: &'a str,
    pub preview: &'a str,
}

/// Renders a concise structural plain-text manifest representation for pasting into editors or
/// chat. Never includes member `preview` content so erased, blocked, or aged-out member bytes
/// cannot linger in SQLite/FTS5.
#[must_use]
pub fn render_handful_plain_text(
    title: Option<&str>,
    members: &[HandfulPlainSummary<'_>],
) -> String {
    let mut out = String::new();
    match title.map(str::trim).filter(|t| !t.is_empty()) {
        Some(t) => {
            out.push_str("Handful: ");
            out.push_str(t);
            out.push_str(&format!(" ({} items)\n", members.len()));
        }
        None => {
            out.push_str(&format!("Handful ({} items)\n", members.len()));
        }
    }
    for (idx, m) in members.iter().enumerate() {
        match m.role {
            Some(tag) => {
                out.push_str(&format!(
                    "{}. [{}] {} ({})\n",
                    idx + 1,
                    tag,
                    m.short_id,
                    m.kind
                ));
            }
            None => {
                out.push_str(&format!("{}. [{}] {}\n", idx + 1, m.kind, m.short_id));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u8) -> ItemId {
        ItemId::from_unix_ms(1_700_000_000_000 + u64::from(n), [n; 10])
    }

    #[test]
    fn validates_roles_and_rejects_duplicates() {
        assert_eq!(validate_handful_role("Voice_Note").unwrap(), "voice_note");
        assert!(validate_handful_role("").is_err());
        assert!(validate_handful_role("bad role!").is_err());

        let m = HandfulManifest::new(
            Some("Bug report".to_owned()),
            vec![
                HandfulMember {
                    item_id: id(1),
                    role: Some("log".to_owned()),
                },
                HandfulMember {
                    item_id: id(2),
                    role: Some("screenshot".to_owned()),
                },
            ],
        )
        .unwrap();
        let bytes = m.to_json_bytes().unwrap();
        assert_eq!(HandfulManifest::from_json_bytes(&bytes).unwrap(), m);

        let dup = HandfulManifest::new(
            None,
            vec![
                HandfulMember {
                    item_id: id(1),
                    role: None,
                },
                HandfulMember {
                    item_id: id(1),
                    role: Some("diff".to_owned()),
                },
            ],
        );
        assert!(dup.is_err());
    }

    #[test]
    fn rejects_empty_and_over_cap() {
        assert!(HandfulManifest::new(None, Vec::new()).is_err());
        let too_many = (0..=MAX_HANDFUL_MEMBERS)
            .map(|i| HandfulMember {
                item_id: id(u8::try_from(i).unwrap()),
                role: None,
            })
            .collect();
        assert!(HandfulManifest::new(None, too_many).is_err());
    }

    #[test]
    fn plain_text_manifest_omits_member_previews() {
        let rendered = render_handful_plain_text(
            Some("Incident"),
            &[
                HandfulPlainSummary {
                    short_id: "01234567",
                    role: Some("log"),
                    kind: "text",
                    preview: "SECRET_TOKEN=must_not_appear",
                },
                HandfulPlainSummary {
                    short_id: "89abcdef",
                    role: None,
                    kind: "image",
                    preview: "sensitive screenshot alt",
                },
            ],
        );
        assert_eq!(
            rendered,
            "Handful: Incident (2 items)\n1. [log] 01234567 (text)\n2. [image] 89abcdef\n"
        );
        assert!(!rendered.contains("SECRET_TOKEN"));
        assert!(!rendered.contains("sensitive screenshot"));
    }
}
