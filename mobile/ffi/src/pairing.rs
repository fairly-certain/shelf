//! Pairing URI and `shelf://inbox` deep-link parser matching `PairingUriParser.kt` and
//! `PairingDeepLink.kt` with a strict input-length cap.

use std::fmt;

use url::Url;

use crate::error::MobileError;

const TOKEN_PREFIX: &str = "shf_";
const SCHEME_SHELF: &str = "shelf";
const HOST_INBOX: &str = "inbox";

/// Hard cap on raw pairing URI input to prevent pathological allocations.
pub const MAX_PAIRING_INPUT_BYTES: usize = 8192;

/// Parsed pairing endpoint and bearer token.
///
/// Custom `Debug` always redacts `token`.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct PairingCredentials {
    pub base_url: String,
    pub token: String,
}

impl fmt::Debug for PairingCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PairingCredentials")
            .field("base_url", &self.base_url)
            .field("token", &"[REDACTED]")
            .finish()
    }
}

/// Returns `true` when `host` is an explicit loopback host (`127.0.0.1` or `localhost`).
#[uniffi::export]
pub fn is_loopback_host(host: &str) -> bool {
    let normalised = host.trim().to_ascii_lowercase();
    normalised == "127.0.0.1" || normalised == "localhost"
}

/// Returns `true` when `raw_url` parses as a URL targeting a loopback host.
#[uniffi::export]
pub fn is_loopback_url(raw_url: &str) -> bool {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_PAIRING_INPUT_BYTES {
        return false;
    }
    let Ok(url) = Url::parse(trimmed) else {
        return false;
    };
    url.host_str().is_some_and(is_loopback_host)
}

/// Parses either a direct `https://...#token=shf_...` pairing URL or a
/// `shelf://inbox?url=...#token=shf_...` deep link.
#[uniffi::export]
pub fn parse_pairing_input(
    raw: &str,
    allow_loopback_http: bool,
) -> Result<PairingCredentials, MobileError> {
    if raw.len() > MAX_PAIRING_INPUT_BYTES {
        return Err(MobileError::invalid_input(format!(
            "Pairing URL exceeds {MAX_PAIRING_INPUT_BYTES} bytes"
        )));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(MobileError::invalid_input("Pairing URL must not be empty"));
    }
    if has_control_chars(trimmed) {
        return Err(MobileError::invalid_input(
            "Pairing URL must not contain control characters",
        ));
    }

    if let Some((scheme, _)) = trimmed.split_once(':')
        && scheme.eq_ignore_ascii_case(SCHEME_SHELF)
    {
        return unwrap_shelf_scheme(trimmed, allow_loopback_http);
    }

    parse_direct_pairing_url(trimmed, allow_loopback_http)
}

fn unwrap_shelf_scheme(
    raw: &str,
    allow_loopback_http: bool,
) -> Result<PairingCredentials, MobileError> {
    let url =
        Url::parse(raw).map_err(|_| MobileError::invalid_input("Invalid pairing URL format"))?;
    let host = url.host_str().unwrap_or("");
    if !host.eq_ignore_ascii_case(HOST_INBOX) {
        return Err(MobileError::invalid_input(format!(
            "Unsupported shelf:// host: {}",
            if host.is_empty() { "none" } else { host }
        )));
    }
    if has_embedded_credentials(raw, &url) {
        return Err(MobileError::invalid_input(
            "Pairing URL must not include embedded credentials",
        ));
    }
    let raw_query = url
        .query()
        .ok_or_else(|| MobileError::invalid_input("shelf://inbox link must include url=..."))?;
    let target_url = extract_single_query_param(raw_query, "url").ok_or_else(|| {
        MobileError::invalid_input("shelf://inbox link is missing a valid url parameter")
    })?;
    let trimmed_target = target_url.trim().trim_end_matches('/');
    if trimmed_target.is_empty() {
        return Err(MobileError::invalid_input(
            "shelf://inbox link is missing a valid url parameter",
        ));
    }
    if has_control_chars(trimmed_target) {
        return Err(MobileError::invalid_input(
            "Target server URL must not contain control characters",
        ));
    }
    if trimmed_target.contains('#') || trimmed_target.contains('?') {
        return Err(MobileError::invalid_input(
            "Target server URL must not include a query string or fragment",
        ));
    }
    let fragment = url
        .fragment()
        .ok_or_else(|| MobileError::invalid_input("Pairing URL must include #token=shf_..."))?;
    let combined = format!("{trimmed_target}#{fragment}");
    if combined.len() > MAX_PAIRING_INPUT_BYTES {
        return Err(MobileError::invalid_input(format!(
            "Pairing URL exceeds {MAX_PAIRING_INPUT_BYTES} bytes"
        )));
    }
    parse_direct_pairing_url(&combined, allow_loopback_http)
}

fn parse_direct_pairing_url(
    raw: &str,
    allow_loopback_http: bool,
) -> Result<PairingCredentials, MobileError> {
    if !raw.contains("://") {
        return Err(MobileError::invalid_input(
            "Pairing URL must include https://",
        ));
    }
    let url =
        Url::parse(raw).map_err(|_| MobileError::invalid_input("Invalid pairing URL format"))?;
    let scheme = url.scheme().to_ascii_lowercase();
    let host = url
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| MobileError::invalid_input("Pairing URL must include a host"))?;
    if has_embedded_credentials(raw, &url) {
        return Err(MobileError::invalid_input(
            "Pairing URL must not include embedded credentials",
        ));
    }

    match scheme.as_str() {
        "https" => {}
        "http" => {
            if !allow_loopback_http || !is_loopback_host(host) {
                return Err(MobileError::insecure_endpoint(
                    "HTTPS is required; plain HTTP is allowed only for loopback debug testing",
                ));
            }
        }
        _ => {
            return Err(MobileError::invalid_input(format!(
                "Unsupported URL scheme: {scheme}"
            )));
        }
    }

    if let Some(q) = url.query()
        && !q.is_empty()
    {
        return Err(MobileError::invalid_input(
            "Pairing token must be placed in the #fragment, never in the query string",
        ));
    }

    let fragment = url
        .fragment()
        .ok_or_else(|| MobileError::invalid_input("Pairing URL must include #token=shf_..."))?;
    let token = extract_token_from_fragment(fragment)
        .ok_or_else(|| MobileError::invalid_input("Pairing fragment is missing a valid token"))?;
    if !token.starts_with(TOKEN_PREFIX) || token.len() <= TOKEN_PREFIX.len() {
        return Err(MobileError::invalid_input(
            "Shelf token must start with shf_",
        ));
    }
    if token.bytes().any(|b| !(0x21..=0x7E).contains(&b)) {
        return Err(MobileError::invalid_input(
            "Shelf token contains invalid characters",
        ));
    }

    let authority = match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    };
    let path = url.path().trim_end_matches('/');
    let base_url = format!("{scheme}://{authority}{path}");
    Ok(PairingCredentials { base_url, token })
}

pub(crate) fn has_control_chars(value: &str) -> bool {
    value
        .chars()
        .any(|ch| (ch as u32) < 0x20 || (ch as u32) == 0x7F)
}

/// Checks both the parsed `Url` and the raw authority slice so empty `https://@host` is also
/// caught even when a parser strips an empty username.
pub(crate) fn has_embedded_credentials(raw: &str, url: &Url) -> bool {
    if !url.username().is_empty() || url.password().is_some() {
        return true;
    }
    let Some((_, after_scheme)) = raw.split_once("://") else {
        return false;
    };
    let authority_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    after_scheme[..authority_end].contains('@')
}

fn extract_token_from_fragment(raw_fragment: &str) -> Option<String> {
    for part in raw_fragment.split('&') {
        let Some((key, raw_value)) = part.split_once('=') else {
            continue;
        };
        if key.trim() == "token" {
            return percent_decode_form(raw_value);
        }
    }
    None
}

fn extract_single_query_param(raw_query: &str, target_key: &str) -> Option<String> {
    let mut found: Option<String> = None;
    for part in raw_query.split('&') {
        if part.is_empty() {
            continue;
        }
        let (key, raw_value) = part.split_once('=')?;
        if key.trim() == target_key {
            if found.is_some() {
                return None;
            }
            found = Some(percent_decode_form(raw_value)?);
        } else {
            // Reject unexpected query parameters (e.g. token passed in query string).
            return None;
        }
    }
    found
}

fn percent_decode_form(input: &str) -> Option<String> {
    let src = input.as_bytes();
    let mut out = Vec::with_capacity(src.len());
    let mut i = 0;
    while i < src.len() {
        match src[i] {
            b'%' => {
                if i + 2 >= src.len() {
                    return None;
                }
                let hi = hex_digit(src[i + 1])?;
                let lo = hex_digit(src[i + 2])?;
                out.push((hi << 4) | lo);
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_redacts_token() {
        let creds = PairingCredentials {
            base_url: "https://shelf.example.ts.net:8445".to_string(),
            token: "shf_supersecret123".to_string(),
        };
        let rendered = format!("{creds:?}");
        assert!(!rendered.contains("supersecret"));
        assert!(rendered.contains("[REDACTED]"));
    }

    #[test]
    fn parses_direct_and_deep_link_pairing_uris() {
        let direct = parse_pairing_input(
            "https://shelf.example.ts.net:8445/inbox/#token=shf_abc123",
            false,
        )
        .expect("direct https pairing should succeed");
        assert_eq!(direct.base_url, "https://shelf.example.ts.net:8445/inbox");
        assert_eq!(direct.token, "shf_abc123");

        let deep = parse_pairing_input(
            "shelf://inbox?url=https%3A%2F%2Fshelf.example.ts.net%3A8445%2F#token=shf_xyz%5F789",
            false,
        )
        .expect("deep link should succeed");
        assert_eq!(deep.base_url, "https://shelf.example.ts.net:8445");
        assert_eq!(deep.token, "shf_xyz_789");
    }

    #[test]
    fn supports_multiple_fragment_params() {
        let parsed = parse_pairing_input(
            "https://shelf.example.ts.net/#mode=inbox&token=shf_frag123&extra=1",
            false,
        )
        .expect("fragment with multiple params should parse");
        assert_eq!(parsed.token, "shf_frag123");

        let with_flag =
            parse_pairing_input("https://shelf.example.ts.net/#flag&token=shf_abc", false)
                .expect("fragment with bare flag before token should parse");
        assert_eq!(with_flag.token, "shf_abc");
    }

    #[test]
    fn enforces_loopback_http_guard() {
        let err = parse_pairing_input("http://127.0.0.1:8445#token=shf_abc", false)
            .expect_err("loopback http must be rejected when disabled");
        assert!(matches!(err, MobileError::InsecureEndpoint { .. }));

        let ok = parse_pairing_input("http://127.0.0.1:8445#token=shf_abc", true)
            .expect("loopback http allowed when enabled");
        assert_eq!(ok.base_url, "http://127.0.0.1:8445");

        let ok_localhost = parse_pairing_input("http://localhost:8445#token=shf_abc", true)
            .expect("localhost http allowed when enabled");
        assert_eq!(ok_localhost.base_url, "http://localhost:8445");

        let non_loopback = parse_pairing_input("http://10.0.0.5:8445#token=shf_abc", true)
            .expect_err("non-loopback http must always be rejected");
        assert!(matches!(non_loopback, MobileError::InsecureEndpoint { .. }));

        assert!(is_loopback_host("LOCALHOST"));
        assert!(is_loopback_host(" 127.0.0.1 "));
        assert!(!is_loopback_host("127.0.0.2"));
        assert!(is_loopback_url("http://127.0.0.1:9000/inbox"));
        assert!(!is_loopback_url("https://example.com"));
    }

    #[test]
    fn rejects_hostile_pairing_inputs() {
        let huge = format!(
            "https://shelf.example.ts.net/#token=shf_{}",
            "a".repeat(100_000)
        );
        assert!(parse_pairing_input(&huge, false).is_err());
        assert!(parse_pairing_input("", false).is_err());
        assert!(parse_pairing_input("   ", false).is_err());
        assert!(
            parse_pairing_input("https://shelf.example.ts.net/\n#token=shf_abc", false).is_err()
        );
        assert!(
            parse_pairing_input("https://shelf.example.ts.net/\x7f#token=shf_abc", false).is_err()
        );
        assert!(
            parse_pairing_input(
                "https://user:pass@shelf.example.ts.net/#token=shf_abc",
                false
            )
            .is_err()
        );
        assert!(
            parse_pairing_input("https://@shelf.example.ts.net/#token=shf_abc", false).is_err()
        );
        assert!(
            parse_pairing_input(
                "https://shelf.example.ts.net/?token=shf_abc#token=shf_abc",
                false
            )
            .is_err()
        );
        assert!(parse_pairing_input("https://shelf.example.ts.net/#token=bad", false).is_err());
        assert!(parse_pairing_input("https://shelf.example.ts.net/#token=shf_", false).is_err());
        assert!(
            parse_pairing_input("https://shelf.example.ts.net/#token=shf_a%20b", false).is_err()
        );
        assert!(
            parse_pairing_input("https://shelf.example.ts.net/#token=shf_abc%ZZ", false).is_err()
        );
        assert!(
            parse_pairing_input(
                "shelf://other?url=https%3A%2F%2Fshelf.example.ts.net#token=shf_abc",
                false
            )
            .is_err()
        );
        assert!(
            parse_pairing_input(
                "shelf://inbox?url=https%3A%2F%2Fshelf.example.ts.net&token=shf_abc#token=shf_abc",
                false
            )
            .is_err()
        );
        assert!(
            parse_pairing_input(
                "shelf://inbox?url=https%3A%2F%2Fshelf.example.ts.net%3Fq%3D1#token=shf_abc",
                false
            )
            .is_err()
        );
        assert!(
            parse_pairing_input(
                "shelf://inbox?url=https%3A%2F%2Fshelf.example.ts.net%23frag#token=shf_abc",
                false
            )
            .is_err()
        );
        assert!(
            parse_pairing_input(
                "shelf://inbox?url=https%3A%2F%2Fa&url=https%3A%2F%2Fb#token=shf_abc",
                false
            )
            .is_err()
        );
        assert!(
            parse_pairing_input(
                "shelf://inbox?url=https%3A%2F%2Fshelf.example.ts.net",
                false
            )
            .is_err()
        );
    }
}
