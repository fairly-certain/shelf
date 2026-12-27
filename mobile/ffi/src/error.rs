//! Unified error surface exported over UniFFI without `message` field collisions on Kotlin.

/// Coarse network failure classification for user-facing error copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum NetworkErrorKind {
    Dns,
    Connect,
    Timeout,
    Tls,
    Other,
}

/// Errors returned by `shelf-mobile-ffi`.
///
/// No variant uses a field named `message` because Kotlin's generated exception subclasses
/// inherit `Throwable.message`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum MobileError {
    #[error("Invalid input: {detail}")]
    InvalidInput { detail: String },

    #[error("Insecure endpoint: {detail}")]
    InsecureEndpoint { detail: String },

    #[error("Unauthorized: {detail}")]
    Unauthorized {
        error_code: Option<String>,
        detail: String,
    },

    #[error("Forbidden: {detail}")]
    Forbidden {
        error_code: Option<String>,
        detail: String,
    },

    #[error("Not found: {detail}")]
    NotFound {
        error_code: Option<String>,
        detail: String,
    },

    #[error("Rate limited: {detail}")]
    RateLimited {
        error_code: Option<String>,
        detail: String,
    },

    #[error("Server error ({status}): {detail}")]
    ServerError {
        status: u16,
        error_code: Option<String>,
        detail: String,
    },

    #[error("HTTP error ({status}): {detail}")]
    HttpError {
        status: u16,
        error_code: Option<String>,
        detail: String,
    },

    #[error("Network error ({kind:?}): {detail}")]
    Network {
        kind: NetworkErrorKind,
        detail: String,
    },

    #[error("Response too large: {detail}")]
    ResponseTooLarge { detail: String },

    #[error("Parse error: {detail}")]
    Parse { detail: String },

    #[error("Request cancelled")]
    Cancelled,
}

impl MobileError {
    pub(crate) fn from_http_status(
        status: u16,
        error_code: Option<String>,
        raw_detail: String,
    ) -> Self {
        let safe_code = error_code.map(|code| redact_tokens(&code));
        let detail = redact_tokens(&raw_detail);
        match status {
            401 => Self::Unauthorized {
                error_code: safe_code,
                detail,
            },
            403 => Self::Forbidden {
                error_code: safe_code,
                detail,
            },
            404 => Self::NotFound {
                error_code: safe_code,
                detail,
            },
            429 => Self::RateLimited {
                error_code: safe_code,
                detail,
            },
            500..=599 => Self::ServerError {
                status,
                error_code: safe_code,
                detail,
            },
            _ => Self::HttpError {
                status,
                error_code: safe_code,
                detail,
            },
        }
    }

    pub(crate) fn invalid_input(detail: impl AsRef<str>) -> Self {
        Self::InvalidInput {
            detail: redact_tokens(detail.as_ref()),
        }
    }

    pub(crate) fn insecure_endpoint(detail: impl AsRef<str>) -> Self {
        Self::InsecureEndpoint {
            detail: redact_tokens(detail.as_ref()),
        }
    }

    pub(crate) fn parse(detail: impl AsRef<str>) -> Self {
        Self::Parse {
            detail: redact_tokens(detail.as_ref()),
        }
    }

    pub(crate) fn response_too_large(detail: impl AsRef<str>) -> Self {
        Self::ResponseTooLarge {
            detail: redact_tokens(detail.as_ref()),
        }
    }

    pub(crate) fn network(kind: NetworkErrorKind, detail: impl AsRef<str>) -> Self {
        Self::Network {
            kind,
            detail: redact_tokens(detail.as_ref()),
        }
    }
}

/// Scrubs Shelf bearer tokens (`shf_...`) from diagnostic strings so secrets never leak into
/// logs, `Debug` output, or error details.
#[uniffi::export]
pub fn redact_tokens(input: &str) -> String {
    if !input.contains("shf_") {
        return input.to_string();
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"shf_") {
            let mut end = i + 4;
            while end < bytes.len() && is_token_char(bytes[end]) {
                end += 1;
            }
            if end > i + 4 {
                out.push_str("shf_[REDACTED]");
                i = end;
                continue;
            }
        }
        let ch = match input[i..].chars().next() {
            Some(c) => c,
            None => break,
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_tokens_and_preserves_surrounding_text() {
        let raw = "Authorization: Bearer shf_abc123_XYZ-99 failed";
        assert_eq!(
            redact_tokens(raw),
            "Authorization: Bearer shf_[REDACTED] failed"
        );
        assert_eq!(redact_tokens("literal shf_ prefix"), "literal shf_ prefix");
        assert_eq!(redact_tokens("plain text"), "plain text");
    }
}
