//! Shared Shelf inbox-v2 mobile core exported to Swift and Kotlin via UniFFI.
//!
//! No manual `unsafe` blocks exist in this crate; UniFFI macros generate the `extern "C"`
//! scaffolding internally.

pub mod client;
pub mod error;
pub mod formatters;
pub mod guard;
pub mod models;
pub mod pairing;

pub use client::{
    MAX_ERROR_BYTES, MAX_JSON_BYTES, MAX_RAW_BYTES, MAX_SSE_EVENT_BYTES, MAX_THUMB_BYTES,
    RawClipData, RequestCancelToken, ShelfInboxClient, SseEventCallback, SseStreamHandle,
};
pub use error::{MobileError, NetworkErrorKind, redact_tokens};
pub use formatters::{
    ClipActionKind, ClipActionPlan, FormattedLink, FormattedProvenance, FriendlyHost,
    LISTEN_COMMAND, ListenerPresenceState, ParsedColour, ParsedHandfulSummary, clip_actions,
    format_age, format_agent_listeners_summary, format_byte_size, format_handful_subtitle,
    format_link_display, format_provenance, format_provenance_plain_line,
    format_trigger_sent_message, friendly_error_message, friendly_host_display,
    has_complete_inline_text, is_complete_fetched_text, is_handful_item,
    is_safe_text_preview_fallback, kind_notification_label, listen_command_text,
    listener_accepts_action, parse_colour_clip, parse_handful_summary, sanitize_title,
    trim_common_indent,
};
pub use guard::{
    ApplyDecision, ClipboardGuardHandle, ECHO_SUPPRESSION_MS, EXTRA_SHELF_ITEM_ID,
    EXTRA_SHELF_ORIGIN, LOCAL_RECENCY_GUARD_MS, LocalBoardSnapshot, MAX_CLIPBOARD_BYTES,
};
pub use models::{
    BatchClipEntry, HandfulMember, HandfulMemberItem, HandoffOffer, InboxActor, InboxItem,
    MeResponse, NowResponse, PostClipResponse, SearchResponse, SseEvent, TriggerListenerInfo,
    TriggerResponse, parse_batch_clip_response_json, parse_handoff_offer_json,
    parse_inbox_item_json, parse_me_response_json, parse_now_response_json,
    parse_post_clip_response_json, parse_search_response_json, parse_sse_event_json,
    parse_trigger_response_json,
};
pub use pairing::{
    MAX_PAIRING_INPUT_BYTES, PairingCredentials, is_loopback_host, is_loopback_url,
    parse_pairing_input,
};

uniffi::setup_scaffolding!();
