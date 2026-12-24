//! Pure domain engine for Shelf: deterministic content classification, search query parsing,
//! privacy filtering, clock abstraction, and CRDT/HLC sync op-log merge rules.

pub mod classify;
pub mod clock;
pub mod merge;
pub mod privacy;
pub mod query;

pub use classify::{ClassificationInput, ClassificationResult, classify, hash_bytes};
pub use clock::{Clock, FakeClock, SystemClock};
pub use merge::{MergeOutcome, apply_sync_op};
pub use privacy::{CaptureDecision, PrivacyPolicy};
pub use query::{ParsedQuery, QueryTerm};

/// Convenience classifier for plain UTF-8 text snippets.
#[must_use]
pub fn classify_text(text: &str) -> ClassificationResult {
    classify(&ClassificationInput {
        plain_text: Some(text),
        ..Default::default()
    })
}
