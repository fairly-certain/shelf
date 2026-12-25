//! Pure domain engine for Shelf: deterministic content classification, search query parsing,
//! privacy filtering, clock abstraction, and CRDT/HLC sync op-log merge rules.

pub mod agent;
pub mod classify;
pub mod clock;
pub mod context;
pub mod merge;
pub mod page;
pub mod privacy;
pub mod query;

pub use agent::{
    AGENT_ACCENT_ARGB, AgentAction, AgentAuditEntry, AgentPolicy, DEFAULT_AGENT_MAX_INLINE_BYTES,
    WireErrorCode, agent_source_app,
};
pub use classify::{ClassificationInput, ClassificationResult, classify, hash_bytes};
pub use clock::{Clock, FakeClock, SystemClock};
pub use context::{
    DiffSummary, JsonSummary, JwtSummary, card_micro_fact, decode_unix_timestamp,
    format_utc_timestamp, inspect_diff, inspect_json_shape, inspect_jwt, preview_extra_facts,
};
pub use merge::{Marks, TIME_ALLOWANCE_MS};
pub use page::Page;
pub use privacy::{CaptureDecision, PrivacyPolicy};
pub use query::{
    LocalTime, ParsedQuery, QueryChip, QueryTerm, SourceFilter, append_folded_for_search,
    fold_for_search,
};

/// Convenience classifier for plain UTF-8 text snippets.
#[must_use]
pub fn classify_text(text: &str) -> ClassificationResult {
    classify(&ClassificationInput {
        plain_text: Some(text),
        ..Default::default()
    })
}
