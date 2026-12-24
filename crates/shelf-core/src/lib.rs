//! Pure domain engine for Shelf: deterministic content classification, search query parsing,
//! privacy filtering, and sync op-log merge rules.

use shelf_protocol::ContentKind;

/// Placeholder baseline classifier replaced in Phase 1 with full colour/URL/code/file recognisers.
#[must_use]
pub fn classify_text_stub(text: &str) -> ContentKind {
    let trimmed = text.trim();
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        ContentKind::Link
    } else {
        ContentKind::Text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stub_classifies_http_links() {
        assert_eq!(
            classify_text_stub("https://fairlycertain.dev"),
            ContentKind::Link
        );
        assert_eq!(classify_text_stub("hello world"), ContentKind::Text);
    }
}
