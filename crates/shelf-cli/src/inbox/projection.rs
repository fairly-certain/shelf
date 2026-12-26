//! Policy-enforcing read projections and wire view builders for `shelf inbox`.
//!
//! Shared between HTTP routes and SSE visibility checks so every read surface enforces
//! identical bundle-blocklist, local-only, and retention-window filtering.

use std::collections::HashMap;

use serde::Serialize;
use shelf_core::{AgentPolicy, Page};
use shelf_protocol::{
    ActorKind, ClipItem, ContentKind, DeviceId, HANDFUL_UTI, HandfulManifest, HandfulMember,
    ItemDetails, ItemId, ItemPresence,
};
use shelf_store::{ShelfStore, ingest::decode_text};

use crate::content::{FILE_URL, is_plain_text, plain_text_of};
use crate::ops::{MAX_HANDFUL_MANIFEST_BYTES, SHORT_ID_DIGITS};

use super::ITEM_INLINE_TEXT_BYTES;

#[derive(Debug, Serialize)]
pub(crate) struct ActorView {
    pub(crate) kind: ActorKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) name: Option<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct HandfulMemberView {
    pub(crate) item_id: String,
    pub(crate) short_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) role: Option<String>,
    pub(crate) status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) item: Option<InboxItemView>,
}

#[derive(Debug, Serialize)]
pub(crate) struct InboxItemView {
    pub(crate) id: String,
    pub(crate) short_id: String,
    pub(crate) kind: ContentKind,
    pub(crate) created_at_ms: u64,
    pub(crate) updated_at_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) title: Option<String>,
    pub(crate) preview_text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) text: Option<String>,
    pub(crate) truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) source_app: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) site: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) source_url: Option<String>,
    pub(crate) is_saved: bool,
    pub(crate) has_thumbnail: bool,
    pub(crate) presence: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) mime: Option<String>,
    pub(crate) byte_size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) actor: Option<ActorView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) from_device: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) match_source: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) score: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) handful_members: Option<Vec<HandfulMemberView>>,
}

pub(crate) fn short_id(id: ItemId) -> String {
    let full = id.to_string();
    full.chars().take(SHORT_ID_DIGITS).collect()
}

pub(crate) const fn presence_label(presence: ItemPresence) -> &'static str {
    match presence {
        ItemPresence::Here => "here",
        ItemPresence::Remote { .. } => "remote",
    }
}

pub(crate) fn phone_read_policy(
    store: &ShelfStore,
) -> Result<AgentPolicy, shelf_store::StoreError> {
    let existing = store.load_agent_policy()?;
    Ok(AgentPolicy {
        allow_read: true,
        allow_put: false,
        allow_live_clipboard_write: false,
        blocked_bundles: existing.blocked_bundles,
        max_inline_bytes: ITEM_INLINE_TEXT_BYTES,
    })
}

pub(crate) fn item_visible_under_policy(
    store: &ShelfStore,
    policy: &AgentPolicy,
    id: ItemId,
    cutoff_ms: Option<u64>,
) -> Result<Option<ClipItem>, shelf_store::StoreError> {
    let Some(item) = store.get_item(id)? else {
        return Ok(None);
    };
    if item.deleted_at_ms.is_some()
        || !policy.can_read_item(
            item.is_local_only,
            item.source_app.as_ref().map(|a| a.bundle_id.as_str()),
        )
    {
        return Ok(None);
    }
    if let Some(c) = cutoff_ms
        && item.updated_at_ms < c
        && !item.is_saved
    {
        return Ok(None);
    }
    Ok(Some(item))
}

pub(crate) fn load_phone_visible_item(
    store: &ShelfStore,
    id: ItemId,
    cutoff_ms: Option<u64>,
) -> Result<Option<ClipItem>, shelf_store::StoreError> {
    let policy = phone_read_policy(store)?;
    item_visible_under_policy(store, &policy, id, cutoff_ms)
}

pub(crate) fn item_thumb_hash(item: &ClipItem) -> Option<shelf_protocol::ContentHash> {
    match &item.details {
        ItemDetails::Image(meta) => meta.thumb_hash,
        ItemDetails::File(meta) => meta.thumb_hash,
        _ => None,
    }
}

pub(crate) fn primary_representation(
    item: &ClipItem,
) -> Option<&shelf_protocol::RepresentationMeta> {
    if item.kind == ContentKind::Image {
        item.representations
            .iter()
            .find(|r| r.mime.starts_with("image/"))
            .or_else(|| item.representations.first())
    } else {
        plain_text_of(item.representations.iter().filter(|r| r.uti != FILE_URL))
            .or_else(|| item.representations.iter().find(|r| is_plain_text(&r.uti)))
            .or_else(|| item.representations.first())
    }
}

pub(crate) fn read_item_plain_text(
    store: &ShelfStore,
    item: &ClipItem,
    max_bytes: usize,
) -> Result<Option<(String, bool)>, shelf_store::StoreError> {
    if matches!(item.kind, ContentKind::Image | ContentKind::File) {
        return Ok(None);
    }
    let Some(rep) = plain_text_of(item.representations.iter().filter(|r| r.uti != FILE_URL)) else {
        return Ok(None);
    };
    let is_utf16 = matches!(
        rep.uti.as_str(),
        "public.utf16-plain-text" | "public.utf16-external-plain-text"
    );
    let read_cap = if is_utf16 {
        max_bytes.saturating_mul(2)
    } else {
        max_bytes
    };
    let Some((mut bytes, mut truncated)) =
        store.content_prefix(item.id, rep.blob_hash, read_cap)?
    else {
        return Ok(None);
    };
    let mut text = if is_utf16 {
        if truncated && bytes.len() % 2 == 1 {
            bytes.pop();
        }
        decode_text(&rep.uti, &bytes)
    } else if truncated {
        match std::str::from_utf8(&bytes) {
            Ok(valid) => valid.to_owned(),
            Err(err) if err.error_len().is_none() => {
                String::from_utf8(bytes[..err.valid_up_to()].to_vec()).unwrap_or_default()
            }
            Err(_) => return Ok(None),
        }
    } else {
        let Ok(s) = String::from_utf8(bytes) else {
            return Ok(None);
        };
        s
    };
    if text.len() > max_bytes {
        let mut end = max_bytes;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        truncated = true;
    }
    Ok(Some((text, truncated)))
}

pub(crate) fn expand_handful_members(
    store: &ShelfStore,
    local_device_id: &DeviceId,
    item: &ClipItem,
    policy: &AgentPolicy,
    cutoff_ms: Option<u64>,
) -> Result<Option<Vec<HandfulMemberView>>, shelf_store::StoreError> {
    let Some(rep) = item.representations.iter().find(|r| r.uti == HANDFUL_UTI) else {
        return Ok(None);
    };
    let Some((bytes, truncated)) =
        store.content_prefix(item.id, rep.blob_hash, MAX_HANDFUL_MANIFEST_BYTES)?
    else {
        return Ok(None);
    };
    if truncated {
        return Ok(None);
    }
    let Ok(manifest) = HandfulManifest::from_json_bytes(&bytes) else {
        return Ok(None);
    };

    enum MemberState {
        Missing,
        OutsideWindow,
        Allowed(usize),
    }

    let mut allowed_items: Vec<ClipItem> = Vec::with_capacity(manifest.members.len());
    let mut states: Vec<(&HandfulMember, MemberState)> = Vec::with_capacity(manifest.members.len());

    for member in &manifest.members {
        let Some(member_item) = store.get_item(member.item_id)? else {
            states.push((member, MemberState::Missing));
            continue;
        };
        if member_item.deleted_at_ms.is_some()
            || !policy.can_read_item(
                member_item.is_local_only,
                member_item
                    .source_app
                    .as_ref()
                    .map(|a| a.bundle_id.as_str()),
            )
        {
            states.push((member, MemberState::Missing));
            continue;
        }
        if let Some(c) = cutoff_ms
            && member_item.updated_at_ms < c
            && !member_item.is_saved
        {
            states.push((member, MemberState::OutsideWindow));
            continue;
        }
        let idx = allowed_items.len();
        allowed_items.push(member_item);
        states.push((member, MemberState::Allowed(idx)));
    }

    let mut views: Vec<Option<InboxItemView>> =
        build_item_views(store, local_device_id, &allowed_items, None, false)?
            .into_iter()
            .map(Some)
            .collect();

    let mut out = Vec::with_capacity(states.len());
    for (member, state) in states {
        match state {
            MemberState::Missing => out.push(HandfulMemberView {
                item_id: member.item_id.to_string(),
                short_id: short_id(member.item_id),
                role: member.role.clone(),
                status: "missing",
                item: None,
            }),
            MemberState::OutsideWindow => out.push(HandfulMemberView {
                item_id: member.item_id.to_string(),
                short_id: short_id(member.item_id),
                role: member.role.clone(),
                status: "outside_window",
                item: None,
            }),
            MemberState::Allowed(idx) => {
                let item_view = views.get_mut(idx).and_then(Option::take);
                out.push(HandfulMemberView {
                    item_id: member.item_id.to_string(),
                    short_id: short_id(member.item_id),
                    role: member.role.clone(),
                    status: "ok",
                    item: item_view,
                });
            }
        }
    }
    Ok(Some(out))
}

pub(crate) fn render_filtered_handful_summary(
    title: Option<&str>,
    members: &[HandfulMemberView],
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
        let tag = m
            .role
            .as_deref()
            .or_else(|| m.item.as_ref().map(|i| i.kind.as_str()))
            .unwrap_or("clip");
        out.push_str(&format!(
            "{}. [{}] {} ({})\n",
            idx + 1,
            tag,
            m.short_id,
            m.status
        ));
    }
    out
}

pub(crate) fn preview_from_summary(summary: &str) -> String {
    const MAX_PREVIEW_CHARS: usize = 200;
    let one_line = summary.split_whitespace().collect::<Vec<_>>().join(" ");
    one_line.chars().take(MAX_PREVIEW_CHARS).collect()
}

pub(crate) fn build_item_views(
    store: &ShelfStore,
    local_device_id: &DeviceId,
    items: &[ClipItem],
    inline_text_cap: Option<usize>,
    include_source_url: bool,
) -> Result<Vec<InboxItemView>, shelf_store::StoreError> {
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<ItemId> = items.iter().map(|i| i.id).collect();
    let provs = store.get_item_provenances(&ids)?;
    let peer_names: HashMap<String, String> = store
        .list_sync_peers(true)?
        .into_iter()
        .map(|p| (p.endpoint_id, p.name))
        .collect();

    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let presence = presence_label(store.item_presence(item));
        let (text, truncated) = match inline_text_cap {
            Some(cap) => match read_item_plain_text(store, item, cap)? {
                Some((s, trunc)) => (Some(s), trunc),
                None => (None, false),
            },
            None => (None, false),
        };
        let has_thumbnail = item_thumb_hash(item).is_some_and(|h| store.blobs().has_thumb(h));
        let primary = primary_representation(item);
        let (actor_opt, _, received) = provs
            .get(&item.id)
            .map(|(a, p, r)| (a.as_ref(), p.as_ref(), *r))
            .unwrap_or((None, None, false));
        let actor = actor_opt.map(|a| ActorView {
            kind: a.kind,
            name: a.name.clone(),
        });
        let from_device = if received || item.origin_device != *local_device_id {
            let dev_key = item.origin_device.as_str();
            Some(
                peer_names
                    .get(dev_key)
                    .cloned()
                    .unwrap_or_else(|| dev_key.to_owned()),
            )
        } else {
            None
        };
        out.push(InboxItemView {
            id: item.id.to_string(),
            short_id: short_id(item.id),
            kind: item.kind,
            created_at_ms: item.created_at_ms,
            updated_at_ms: item.updated_at_ms,
            title: item.title.clone(),
            preview_text: item.preview_text.clone(),
            text,
            truncated,
            source_app: item.source_app.as_ref().map(|a| a.name.clone()),
            site: item
                .source_url
                .as_deref()
                .and_then(Page::parse)
                .map(|page| page.site().to_owned()),
            source_url: include_source_url
                .then(|| item.source_url.clone())
                .flatten(),
            is_saved: item.is_saved,
            has_thumbnail,
            presence,
            mime: primary.map(|r| r.mime.clone()),
            byte_size: primary.map_or(0, |r| r.byte_size),
            actor,
            from_device,
            match_source: None,
            score: None,
            handful_members: None,
        });
    }
    Ok(out)
}

pub(crate) fn safe_download_mime(mime: &str) -> (&'static str, &'static str, bool) {
    match mime.trim().to_ascii_lowercase().as_str() {
        "image/png" => ("image/png", "png", false),
        "image/jpeg" => ("image/jpeg", "jpg", false),
        "image/webp" => ("image/webp", "webp", false),
        "image/gif" => ("image/gif", "gif", false),
        "text/plain" | "text/plain;charset=utf-8" | "text/plain; charset=utf-8" => {
            ("text/plain; charset=utf-8", "txt", false)
        }
        _ => ("application/octet-stream", "bin", true),
    }
}
