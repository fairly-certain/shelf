//! UniFFI wire-contract models and JSON parsers matching `contracts/inbox-v2/*.json` and
//! `ShelfModels.kt`.
//!
//! `HandfulMemberItem` breaks the `InboxItem -> HandfulMember -> InboxItem` recursion so Swift
//! value-type structs compile cleanly with zero post-codegen patching.

use serde_json::{Map, Value};

use crate::error::MobileError;

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct InboxActor {
    pub kind: String,
    pub name: String,
}

/// Leaf representation of an item embedded inside a `HandfulMember` (non-recursive).
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct HandfulMemberItem {
    pub id: String,
    pub short_id: String,
    pub kind: String,
    pub title: Option<String>,
    pub preview_text: String,
    pub text: Option<String>,
    pub truncated: bool,
    pub mime: String,
    pub byte_size: i64,
    pub source_app: Option<String>,
    pub site: Option<String>,
    pub source_url: Option<String>,
    pub from_device: Option<String>,
    pub actor: Option<InboxActor>,
    pub in_reply_to: Option<String>,
    pub auto_copy_eligible: bool,
    pub is_saved: bool,
    pub has_thumbnail: bool,
    pub presence: String,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub match_source: Option<String>,
    pub score: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct HandfulMember {
    pub item_id: String,
    pub short_id: String,
    pub role: Option<String>,
    pub status: String,
    pub item: Option<HandfulMemberItem>,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct InboxItem {
    pub id: String,
    pub short_id: String,
    pub kind: String,
    pub title: Option<String>,
    pub preview_text: String,
    pub text: Option<String>,
    pub truncated: bool,
    pub mime: String,
    pub byte_size: i64,
    pub source_app: Option<String>,
    pub site: Option<String>,
    pub source_url: Option<String>,
    pub from_device: Option<String>,
    pub actor: Option<InboxActor>,
    pub in_reply_to: Option<String>,
    pub auto_copy_eligible: bool,
    pub is_saved: bool,
    pub has_thumbnail: bool,
    pub presence: String,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub match_source: Option<String>,
    pub score: Option<f64>,
    pub handful_members: Vec<HandfulMember>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct TriggerListenerInfo {
    pub name: String,
    pub actions: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct TriggerResponse {
    pub recorded: bool,
    pub seq: Option<i64>,
    pub event_id: Option<String>,
    pub request_id: Option<String>,
    pub deduplicated: bool,
    pub listener_notified: bool,
    pub active_listeners: Vec<TriggerListenerInfo>,
    pub active_listener_count: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MeResponse {
    pub device: String,
    pub scope: String,
    pub capabilities: Vec<String>,
    pub max_age_secs: Option<i64>,
    /// `None` when the server omits `trigger_listeners` or sends `null` (legacy servers).
    pub trigger_listeners: Option<Vec<TriggerListenerInfo>>,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct NowResponse {
    pub device: String,
    pub scope: String,
    pub capabilities: Vec<String>,
    pub item: Option<InboxItem>,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct SearchResponse {
    pub count: i32,
    pub items: Vec<InboxItem>,
    pub has_more: bool,
    pub next_cursor: Option<String>,
    pub meaning_status: Option<String>,
    pub meaning_note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct PostClipResponse {
    pub item: Option<InboxItem>,
    pub id: String,
    pub short_id: String,
    pub kind: String,
    pub byte_size: i64,
    pub deduplicated: bool,
    pub listener_notified: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct HandoffOffer {
    pub offer_id: String,
    pub item_id: String,
    pub from_device: String,
    pub to_device: String,
    pub status: String,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub expires_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct SseEvent {
    pub seq: Option<i64>,
    pub event_type: String,
    pub event_id: Option<String>,
    pub item_id: Option<String>,
    pub source: Option<String>,
    pub actor_name: Option<String>,
    pub device_id: Option<String>,
    pub at_ms: Option<i64>,
    pub current_seq: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum BatchClipEntry {
    Text {
        text: String,
        title: Option<String>,
        url: Option<String>,
        save: bool,
    },
    Image {
        bytes: Vec<u8>,
        mime: String,
        title: Option<String>,
        url: Option<String>,
        save: bool,
    },
}

#[uniffi::export]
pub fn parse_me_response_json(json: &str) -> Result<MeResponse, MobileError> {
    let obj = parse_object(json)?;
    let device = req_string(&obj, "device")?;
    let trigger_listeners = match obj.get("trigger_listeners") {
        None | Some(Value::Null) => None,
        Some(value) => Some(parse_trigger_listeners_value(value)),
    };
    Ok(MeResponse {
        device,
        scope: opt_string_or_default(&obj, "scope", ""),
        capabilities: opt_string_vec(&obj, "capabilities"),
        max_age_secs: opt_i64(&obj, "max_age_secs"),
        trigger_listeners,
    })
}

#[uniffi::export]
pub fn parse_now_response_json(json: &str) -> Result<NowResponse, MobileError> {
    let obj = parse_object(json)?;
    let item = match obj.get("item") {
        Some(Value::Object(item_obj)) => Some(parse_inbox_item_obj(item_obj)?),
        None | Some(Value::Null) => None,
        Some(_) => {
            return Err(MobileError::parse(
                "Expected 'item' to be an object or null",
            ));
        }
    };
    Ok(NowResponse {
        device: opt_string_or_default(&obj, "device", ""),
        scope: opt_string_or_default(&obj, "scope", ""),
        capabilities: opt_string_vec(&obj, "capabilities"),
        item,
    })
}

#[uniffi::export]
pub fn parse_search_response_json(json: &str) -> Result<SearchResponse, MobileError> {
    let obj = parse_object(json)?;
    let mut items = Vec::new();
    if let Some(arr) = obj.get("items").and_then(Value::as_array) {
        items.reserve(arr.len());
        for entry in arr {
            let item_obj = entry
                .as_object()
                .ok_or_else(|| MobileError::parse("Expected search item to be an object"))?;
            items.push(parse_inbox_item_obj(item_obj)?);
        }
    }
    let default_count = i32::try_from(items.len()).unwrap_or(i32::MAX);
    Ok(SearchResponse {
        count: opt_i32(&obj, "count").unwrap_or(default_count),
        items,
        has_more: opt_bool(&obj, "has_more", false),
        next_cursor: opt_string(&obj, "next_cursor"),
        meaning_status: opt_string(&obj, "meaning_status"),
        meaning_note: opt_string(&obj, "meaning_note"),
    })
}

#[uniffi::export]
pub fn parse_inbox_item_json(json: &str) -> Result<InboxItem, MobileError> {
    let obj = parse_object(json)?;
    parse_inbox_item_obj(&obj)
}

#[uniffi::export]
pub fn parse_trigger_response_json(json: &str) -> Result<TriggerResponse, MobileError> {
    let obj = parse_object(json)?;
    let recorded = match obj.get("recorded") {
        None | Some(Value::Null) => true,
        Some(v) => v.as_bool().unwrap_or(true),
    };
    let active_listeners = match obj.get("active_listeners") {
        None | Some(Value::Null) => Vec::new(),
        Some(value) => parse_trigger_listeners_value(value),
    };
    Ok(TriggerResponse {
        recorded,
        seq: opt_i64(&obj, "seq"),
        event_id: opt_string(&obj, "event_id"),
        request_id: opt_string(&obj, "request_id"),
        deduplicated: opt_bool(&obj, "deduplicated", false),
        listener_notified: opt_bool(&obj, "listener_notified", false),
        active_listeners,
        active_listener_count: opt_i32(&obj, "active_listener_count"),
    })
}

#[uniffi::export]
pub fn parse_post_clip_response_json(json: &str) -> Result<PostClipResponse, MobileError> {
    let obj = parse_object(json)?;
    let item_obj = obj
        .get("item")
        .and_then(Value::as_object)
        .ok_or_else(|| MobileError::parse("Missing object field 'item'"))?;
    let full_item =
        if item_obj.contains_key("preview_text") || item_obj.contains_key("created_at_ms") {
            Some(parse_inbox_item_obj(item_obj)?)
        } else {
            None
        };
    Ok(PostClipResponse {
        item: full_item,
        id: req_string(item_obj, "id")?,
        short_id: opt_string_or_default(item_obj, "short_id", ""),
        kind: opt_string_or_default(item_obj, "kind", "text"),
        byte_size: opt_i64(item_obj, "byte_size").unwrap_or(0),
        deduplicated: opt_bool(&obj, "deduplicated", false),
        listener_notified: opt_bool(&obj, "listener_notified", false),
    })
}

#[uniffi::export]
pub fn parse_batch_clip_response_json(json: &str) -> Result<Vec<String>, MobileError> {
    let obj = parse_object(json)?;
    let Some(arr) = obj.get("items").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut ids = Vec::with_capacity(arr.len());
    for entry in arr {
        let entry_obj = entry
            .as_object()
            .ok_or_else(|| MobileError::parse("Expected batch item entry to be an object"))?;
        if let Some(item_obj) = entry_obj.get("item").and_then(Value::as_object) {
            ids.push(req_string(item_obj, "id")?);
        }
    }
    Ok(ids)
}

#[uniffi::export]
pub fn parse_handoff_offer_json(json: &str) -> Result<HandoffOffer, MobileError> {
    let obj = parse_object(json)?;
    Ok(HandoffOffer {
        offer_id: req_string(&obj, "offer_id")?,
        item_id: req_string(&obj, "item_id")?,
        from_device: opt_string_or_default(&obj, "from_device", ""),
        to_device: opt_string_or_default(&obj, "to_device", ""),
        status: opt_string_or_default(&obj, "status", "pending"),
        created_at_ms: opt_i64(&obj, "created_at_ms").unwrap_or(0),
        updated_at_ms: opt_i64(&obj, "updated_at_ms").unwrap_or(0),
        expires_at_ms: opt_i64(&obj, "expires_at_ms").unwrap_or(0),
    })
}

#[uniffi::export]
pub fn parse_sse_event_json(
    event_type: Option<String>,
    sse_id: Option<String>,
    data: &str,
) -> Result<Option<SseEvent>, MobileError> {
    let trimmed = data.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let obj = parse_object(trimmed)?;
    let resolved_type = event_type
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| opt_string(&obj, "kind"))
        .unwrap_or_else(|| "event".to_string());
    let seq = opt_i64(&obj, "seq").or_else(|| {
        if resolved_type == "reset" {
            None
        } else {
            sse_id
                .as_deref()
                .map(str::trim)
                .and_then(|s| s.parse::<i64>().ok())
        }
    });
    Ok(Some(SseEvent {
        seq,
        event_type: resolved_type,
        event_id: opt_string(&obj, "event_id"),
        item_id: opt_string(&obj, "item_id"),
        source: opt_string(&obj, "source"),
        actor_name: opt_string(&obj, "actor_name"),
        device_id: opt_string(&obj, "device_id"),
        at_ms: opt_i64(&obj, "at_ms"),
        current_seq: opt_i64(&obj, "current_seq"),
    }))
}

fn parse_inbox_item_obj(obj: &Map<String, Value>) -> Result<InboxItem, MobileError> {
    let actor = parse_actor(obj);
    let mut handful_members = Vec::new();
    if let Some(arr) = obj.get("handful_members").and_then(Value::as_array) {
        handful_members.reserve(arr.len());
        for member_val in arr {
            let Some(m) = member_val.as_object() else {
                continue;
            };
            let item = match m.get("item") {
                Some(Value::Object(member_item_obj)) => {
                    Some(parse_handful_member_item_obj(member_item_obj)?)
                }
                None | Some(Value::Null) => None,
                Some(_) => {
                    return Err(MobileError::parse(
                        "Expected handful member 'item' to be an object or null",
                    ));
                }
            };
            handful_members.push(HandfulMember {
                item_id: req_string(m, "item_id")?,
                short_id: opt_string_or_default(m, "short_id", ""),
                role: opt_string(m, "role"),
                status: opt_string_or_default(m, "status", "missing"),
                item,
            });
        }
    }

    let source_app = opt_string(obj, "source_app");
    let in_reply_to = opt_string(obj, "in_reply_to")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let auto_copy_eligible = resolve_auto_copy_eligible(
        obj,
        actor.as_ref(),
        source_app.as_deref(),
        in_reply_to.as_deref(),
    );

    Ok(InboxItem {
        id: req_string(obj, "id")?,
        short_id: opt_string_or_default(obj, "short_id", ""),
        kind: opt_string_or_default(obj, "kind", "text"),
        title: opt_string(obj, "title"),
        preview_text: opt_string_or_default(obj, "preview_text", ""),
        text: opt_string(obj, "text"),
        truncated: opt_bool(obj, "truncated", false),
        mime: opt_string(obj, "mime").unwrap_or_else(|| "application/octet-stream".to_string()),
        byte_size: opt_i64(obj, "byte_size").unwrap_or(0),
        source_app,
        site: opt_string(obj, "site"),
        source_url: opt_string(obj, "source_url"),
        from_device: opt_string(obj, "from_device"),
        actor,
        in_reply_to,
        auto_copy_eligible,
        is_saved: opt_bool(obj, "is_saved", false),
        has_thumbnail: opt_bool(obj, "has_thumbnail", false),
        presence: opt_string_or_default(obj, "presence", "here"),
        created_at_ms: opt_i64(obj, "created_at_ms").unwrap_or(0),
        updated_at_ms: opt_i64(obj, "updated_at_ms").unwrap_or(0),
        match_source: opt_string(obj, "match_source"),
        score: opt_f64(obj, "score"),
        handful_members,
    })
}

fn parse_handful_member_item_obj(
    obj: &Map<String, Value>,
) -> Result<HandfulMemberItem, MobileError> {
    let actor = parse_actor(obj);
    let source_app = opt_string(obj, "source_app");
    let in_reply_to = opt_string(obj, "in_reply_to")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let auto_copy_eligible = resolve_auto_copy_eligible(
        obj,
        actor.as_ref(),
        source_app.as_deref(),
        in_reply_to.as_deref(),
    );

    Ok(HandfulMemberItem {
        id: req_string(obj, "id")?,
        short_id: opt_string_or_default(obj, "short_id", ""),
        kind: opt_string_or_default(obj, "kind", "text"),
        title: opt_string(obj, "title"),
        preview_text: opt_string_or_default(obj, "preview_text", ""),
        text: opt_string(obj, "text"),
        truncated: opt_bool(obj, "truncated", false),
        mime: opt_string(obj, "mime").unwrap_or_else(|| "application/octet-stream".to_string()),
        byte_size: opt_i64(obj, "byte_size").unwrap_or(0),
        source_app,
        site: opt_string(obj, "site"),
        source_url: opt_string(obj, "source_url"),
        from_device: opt_string(obj, "from_device"),
        actor,
        in_reply_to,
        auto_copy_eligible,
        is_saved: opt_bool(obj, "is_saved", false),
        has_thumbnail: opt_bool(obj, "has_thumbnail", false),
        presence: opt_string_or_default(obj, "presence", "here"),
        created_at_ms: opt_i64(obj, "created_at_ms").unwrap_or(0),
        updated_at_ms: opt_i64(obj, "updated_at_ms").unwrap_or(0),
        match_source: opt_string(obj, "match_source"),
        score: opt_f64(obj, "score"),
    })
}

fn parse_actor(obj: &Map<String, Value>) -> Option<InboxActor> {
    let actor_obj = obj.get("actor").and_then(Value::as_object)?;
    Some(InboxActor {
        kind: opt_string_or_default(actor_obj, "kind", ""),
        name: opt_string_or_default(actor_obj, "name", ""),
    })
}

/// Derives `auto_copy_eligible` when reading wire JSON. If the server explicitly supplied the
/// field, honour it; for legacy payloads omitting it, fail safe (`false`) whenever `in_reply_to`
/// is non-empty, `actor.kind` is `"agent"`, or `source_app` identifies an agent (`agent.*` or
/// `Agent · ...`).
fn resolve_auto_copy_eligible(
    obj: &Map<String, Value>,
    actor: Option<&InboxActor>,
    source_app: Option<&str>,
    in_reply_to: Option<&str>,
) -> bool {
    if let Some(explicit) = obj.get("auto_copy_eligible").and_then(Value::as_bool) {
        return explicit;
    }
    if in_reply_to.is_some_and(|s| !s.trim().is_empty()) {
        return false;
    }
    if actor.is_some_and(|a| a.kind.eq_ignore_ascii_case("agent")) {
        return false;
    }
    if source_app.is_some_and(|s| {
        let trimmed = s.trim();
        trimmed
            .get(..6)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("agent."))
            || trimmed.starts_with("Agent · ")
    }) {
        return false;
    }
    true
}

fn parse_trigger_listeners_value(value: &Value) -> Vec<TriggerListenerInfo> {
    let Some(arr) = value.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(arr.len());
    for entry in arr {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let Some(name) = opt_string(obj, "name")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let actions = obj
            .get("actions")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        out.push(TriggerListenerInfo { name, actions });
    }
    out
}

fn parse_object(json: &str) -> Result<Map<String, Value>, MobileError> {
    let value: Value = serde_json::from_str(json)
        .map_err(|err| MobileError::parse(format!("Invalid JSON payload: {err}")))?;
    match value {
        Value::Object(map) => Ok(map),
        _ => Err(MobileError::parse("Expected top-level JSON object")),
    }
}

fn req_string(obj: &Map<String, Value>, key: &str) -> Result<String, MobileError> {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| MobileError::parse(format!("Missing string field '{key}'")))
}

fn opt_string(obj: &Map<String, Value>, key: &str) -> Option<String> {
    match obj.get(key) {
        Some(Value::String(s)) => Some(s.clone()),
        _ => None,
    }
}

fn opt_string_or_default(obj: &Map<String, Value>, key: &str, default_val: &str) -> String {
    opt_string(obj, key).unwrap_or_else(|| default_val.to_string())
}

fn opt_i64(obj: &Map<String, Value>, key: &str) -> Option<i64> {
    obj.get(key).and_then(Value::as_i64)
}

fn opt_i32(obj: &Map<String, Value>, key: &str) -> Option<i32> {
    opt_i64(obj, key).and_then(|v| i32::try_from(v).ok())
}

fn opt_f64(obj: &Map<String, Value>, key: &str) -> Option<f64> {
    obj.get(key).and_then(Value::as_f64)
}

fn opt_bool(obj: &Map<String, Value>, key: &str, default_val: bool) -> bool {
    obj.get(key).and_then(Value::as_bool).unwrap_or(default_val)
}

fn opt_string_vec(obj: &Map<String, Value>, key: &str) -> Vec<String> {
    let Some(arr) = obj.get(key).and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut seen = Vec::with_capacity(arr.len());
    for entry in arr {
        if let Some(s) = entry.as_str()
            && !s.is_empty()
            && !seen.iter().any(|existing: &String| existing == s)
        {
            seen.push(s.to_string());
        }
    }
    seen
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> String {
        let path = format!(
            "{}/../../contracts/inbox-v2/{name}",
            env!("CARGO_MANIFEST_DIR")
        );
        std::fs::read_to_string(&path)
            .unwrap_or_else(|err| panic!("failed to read fixture {path}: {err}"))
    }

    #[test]
    fn parses_all_eleven_inbox_v2_fixtures() {
        let me = parse_me_response_json(&fixture("me.json")).expect("me.json");
        assert_eq!(me.device, "Contract Phone");
        assert_eq!(me.scope, "read-write");
        assert_eq!(me.max_age_secs, Some(86_400));
        assert!(me.capabilities.contains(&"trigger".to_string()));
        let listeners = me.trigger_listeners.expect("trigger_listeners present");
        assert_eq!(listeners.len(), 1);
        assert_eq!(listeners[0].name, "Contract Agent");
        assert!(listeners[0].actions.is_empty());

        let now = parse_now_response_json(&fixture("now.json")).expect("now.json");
        assert_eq!(now.device, "Contract Phone");
        let now_item = now.item.expect("now item");
        assert_eq!(now_item.id, "019b5786-a300-70ac-bfdc-9dbf084c5b70");
        assert_eq!(now_item.site.as_deref(), Some("example.com"));

        let text_item = parse_inbox_item_json(&fixture("item_text.json")).expect("item_text.json");
        assert_eq!(text_item.title.as_deref(), Some("Golden note"));
        assert_eq!(text_item.text.as_deref(), Some("hello golden world"));
        assert_eq!(text_item.actor.expect("actor").kind, "human");

        let handful_item =
            parse_inbox_item_json(&fixture("item_handful.json")).expect("item_handful.json");
        assert_eq!(handful_item.handful_members.len(), 2);
        assert_eq!(handful_item.handful_members[0].role.as_deref(), Some("log"));
        assert_eq!(handful_item.handful_members[0].status, "ok");
        assert_eq!(
            handful_item.handful_members[0]
                .item
                .as_ref()
                .expect("embedded leaf item")
                .preview_text,
            "golden log entry"
        );
        assert_eq!(handful_item.handful_members[1].status, "missing");
        assert!(handful_item.handful_members[1].item.is_none());

        let search = parse_search_response_json(&fixture("search.json")).expect("search.json");
        assert_eq!(search.count, 1);
        assert!(!search.has_more);
        assert_eq!(search.next_cursor, None);
        assert_eq!(search.items[0].match_source.as_deref(), Some("exact"));

        let post =
            parse_post_clip_response_json(&fixture("post_clip.json")).expect("post_clip.json");
        assert_eq!(post.id, "019b5786-a300-70ac-bfdc-9dbf084c5b70");
        assert!(post.item.is_some());
        assert!(!post.deduplicated);
        assert!(!post.listener_notified);

        let batch_ids = parse_batch_clip_response_json(&fixture("post_batch_handful.json"))
            .expect("post_batch_handful.json");
        assert_eq!(
            batch_ids,
            vec![
                "019b5786-a6e8-707b-b395-edd6a2925b0e",
                "019b5786-a6e8-771e-8957-b14b52f679ce",
            ]
        );

        let handoff = parse_handoff_offer_json(&fixture("handoff.json")).expect("handoff.json");
        assert_eq!(handoff.offer_id, "off_e8890ff7392f");
        assert_eq!(handoff.to_device, "MacBook");
        assert_eq!(handoff.status, "offered");

        let delivered = parse_trigger_response_json(&fixture("trigger_delivered.json"))
            .expect("trigger_delivered.json");
        assert!(delivered.recorded);
        assert_eq!(delivered.active_listener_count, Some(1));
        assert_eq!(delivered.active_listeners.len(), 1);

        let no_listener = parse_trigger_response_json(&fixture("trigger_no_listener.json"))
            .expect("trigger_no_listener.json");
        assert!(!no_listener.recorded);
        assert_eq!(no_listener.active_listener_count, Some(0));
        assert!(no_listener.active_listeners.is_empty());

        let sse_raw: Vec<Value> =
            serde_json::from_str(&fixture("sse_events.json")).expect("sse_events.json array");
        assert_eq!(sse_raw.len(), 5);
        for entry in &sse_raw {
            let ev_type = entry
                .get("event")
                .and_then(Value::as_str)
                .map(str::to_string);
            let ev_id = entry.get("id").and_then(Value::as_str).map(str::to_string);
            let data = entry.get("data").and_then(Value::as_str).expect("data str");
            let parsed = parse_sse_event_json(ev_type.clone(), ev_id, data)
                .expect("sse event parses")
                .expect("sse event non-empty");
            assert_eq!(Some(parsed.event_type.as_str()), ev_type.as_deref());
            if parsed.event_type == "reset" {
                assert_eq!(parsed.current_seq, Some(0));
                assert_eq!(parsed.seq, None);
            } else {
                assert!(parsed.seq.is_some());
            }
        }
    }

    #[test]
    fn me_response_distinguishes_absent_null_and_empty_trigger_listeners() {
        let absent = parse_me_response_json(r#"{"device":"Phone","capabilities":[]}"#)
            .expect("legacy me without field");
        assert!(absent.trigger_listeners.is_none());

        let null_field = parse_me_response_json(
            r#"{"device":"Phone","capabilities":[],"trigger_listeners":null}"#,
        )
        .expect("legacy me with null field");
        assert!(null_field.trigger_listeners.is_none());

        let empty_arr = parse_me_response_json(
            r#"{"device":"Phone","capabilities":[],"trigger_listeners":[]}"#,
        )
        .expect("modern me with empty array");
        assert_eq!(empty_arr.trigger_listeners, Some(Vec::new()));
    }

    #[test]
    fn sse_parser_handles_empty_data_and_missing_seq() {
        assert_eq!(
            parse_sse_event_json(None, None, "   ").expect("empty"),
            None
        );
        let ev = parse_sse_event_json(None, Some("42".to_string()), r#"{"kind":"stored"}"#)
            .expect("fallback seq and kind")
            .expect("some");
        assert_eq!(ev.seq, Some(42));
        assert_eq!(ev.event_type, "stored");

        let reset = parse_sse_event_json(
            Some("reset".to_string()),
            Some("42".to_string()),
            r#"{"current_seq":50,"reason":"lagged"}"#,
        )
        .expect("reset ignores stale sse_id")
        .expect("some");
        assert_eq!(reset.event_type, "reset");
        assert_eq!(reset.seq, None);
        assert_eq!(reset.current_seq, Some(50));
    }

    #[test]
    fn trigger_response_preserves_idempotency_fields_and_legacy_defaults() {
        let legacy = parse_trigger_response_json(r#"{"recorded":true,"listener_notified":false}"#)
            .expect("legacy trigger");
        assert!(legacy.recorded);
        assert_eq!(legacy.seq, None);
        assert_eq!(legacy.event_id, None);
        assert_eq!(legacy.request_id, None);
        assert!(!legacy.deduplicated);

        let deduped = parse_trigger_response_json(
            r#"{"recorded":true,"deduplicated":true,"seq":42,"event_id":"ev-abc","request_id":"req-1","listener_notified":false,"active_listeners":[],"active_listener_count":0}"#,
        )
        .expect("deduplicated trigger");
        assert!(deduped.recorded);
        assert!(deduped.deduplicated);
        assert_eq!(deduped.seq, Some(42));
        assert_eq!(deduped.event_id.as_deref(), Some("ev-abc"));
        assert_eq!(deduped.request_id.as_deref(), Some("req-1"));
    }

    #[test]
    fn inbox_item_parses_agent_offer_and_defaults_human_copies_eligible() {
        let legacy = parse_inbox_item_json(&fixture("item_text.json")).expect("legacy item");
        assert!(legacy.auto_copy_eligible);
        assert_eq!(legacy.in_reply_to, None);

        let offer = parse_inbox_item_json(
            r#"{
                "id":"019b5786-a300-70ac-bfdc-9dbf084c5b70",
                "short_id":"019b5786-a30",
                "kind":"text",
                "preview_text":"reply",
                "in_reply_to":"019b5786-0000-70ac-bfdc-9dbf084c5b70",
                "auto_copy_eligible":false
            }"#,
        )
        .expect("agent offer");
        assert!(!offer.auto_copy_eligible);
        assert_eq!(
            offer.in_reply_to.as_deref(),
            Some("019b5786-0000-70ac-bfdc-9dbf084c5b70")
        );

        // Legacy server payloads omitting auto_copy_eligible fail safe for agents and replies.
        let legacy_agent_actor = parse_inbox_item_json(
            r#"{
                "id":"019b5786-a300-70ac-bfdc-9dbf084c5b71",
                "short_id":"019b5786-a30",
                "kind":"text",
                "preview_text":"agent draft",
                "actor":{"kind":"agent","name":"codex"}
            }"#,
        )
        .expect("legacy agent actor");
        assert!(!legacy_agent_actor.auto_copy_eligible);

        let legacy_agent_source = parse_inbox_item_json(
            r#"{
                "id":"019b5786-a300-70ac-bfdc-9dbf084c5b72",
                "short_id":"019b5786-a30",
                "kind":"text",
                "preview_text":"agent draft",
                "source_app":"Agent · codex"
            }"#,
        )
        .expect("legacy agent display name");
        assert!(!legacy_agent_source.auto_copy_eligible);

        let legacy_agent_bundle = parse_inbox_item_json(
            r#"{
                "id":"019b5786-a300-70ac-bfdc-9dbf084c5b73",
                "short_id":"019b5786-a30",
                "kind":"text",
                "preview_text":"agent draft",
                "source_app":"agent.codex"
            }"#,
        )
        .expect("legacy agent bundle");
        assert!(!legacy_agent_bundle.auto_copy_eligible);

        let legacy_reply = parse_inbox_item_json(
            r#"{
                "id":"019b5786-a300-70ac-bfdc-9dbf084c5b74",
                "short_id":"019b5786-a30",
                "kind":"text",
                "preview_text":"reply",
                "in_reply_to":"019b5786-0000-70ac-bfdc-9dbf084c5b70"
            }"#,
        )
        .expect("legacy reply");
        assert!(!legacy_reply.auto_copy_eligible);
    }
}
