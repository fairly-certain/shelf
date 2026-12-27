//! Policy-enforcing read projections and wire view builders for `shelf inbox`.
//!
//! Shared between HTTP routes and SSE visibility checks so every read surface enforces
//! identical bundle-blocklist, local-only, and retention-window filtering.

use std::collections::HashMap;

use serde::Serialize;
use shelf_core::{AgentPolicy, Page};
use shelf_protocol::{
    ActorKind, ClipItem, ContentKind, DeviceId, ItemDetails, ItemId, ItemPresence,
};
use shelf_store::{ItemReadStatus, ShelfStore, ingest::decode_text};

use crate::content::{FILE_URL, is_plain_text, plain_text_of};
use crate::ops::SHORT_ID_DIGITS;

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

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if requires a &bool predicate"
)]
const fn is_true(v: &bool) -> bool {
    *v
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
    pub(crate) in_reply_to: Option<String>,
    #[serde(skip_serializing_if = "is_true")]
    pub(crate) auto_copy_eligible: bool,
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
    match store.project_item_for_policy(id, policy, cutoff_ms)? {
        ItemReadStatus::Visible(item) => Ok(Some(*item)),
        ItemReadStatus::OutsideWindow | ItemReadStatus::Denied | ItemReadStatus::Missing => {
            Ok(None)
        }
    }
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
    let Some(projected) = store.resolve_handful_for_policy(item, policy, cutoff_ms)? else {
        return Ok(None);
    };

    let mut allowed_items: Vec<ClipItem> = Vec::with_capacity(projected.members.len());
    let mut meta: Vec<(ItemId, Option<String>, &'static str, Option<usize>)> =
        Vec::with_capacity(projected.members.len());

    for member in projected.members {
        match member.status {
            ItemReadStatus::Visible(member_item) => {
                let idx = allowed_items.len();
                allowed_items.push(*member_item);
                meta.push((member.item_id, member.role, "ok", Some(idx)));
            }
            ItemReadStatus::OutsideWindow => {
                meta.push((member.item_id, member.role, "outside_window", None));
            }
            ItemReadStatus::Denied | ItemReadStatus::Missing => {
                // Collapse denied and missing members alike to avoid an existence oracle.
                meta.push((member.item_id, member.role, "missing", None));
            }
        }
    }

    let mut views: Vec<Option<InboxItemView>> =
        build_item_views(store, local_device_id, &allowed_items, None, false)?
            .into_iter()
            .map(Some)
            .collect();

    let out = meta
        .into_iter()
        .map(|(item_id, role, status, idx_opt)| HandfulMemberView {
            item_id: item_id.to_string(),
            short_id: short_id(item_id),
            role,
            status,
            item: idx_opt.and_then(|idx| views.get_mut(idx).and_then(Option::take)),
        })
        .collect();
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
    let latest_occs = store.get_latest_item_occurrences(&ids)?;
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
        let (actor_opt, prov_opt, received) = provs
            .get(&item.id)
            .map(|(a, p, r)| (a.as_ref(), p.as_ref(), *r))
            .unwrap_or((None, None, false));
        let actor = actor_opt.map(|a| ActorView {
            kind: a.kind,
            name: a.name.clone(),
        });
        // Derive auto_copy_eligible and in_reply_to from the latest occurrence when present so
        // content deduplication (human -> agent or agent -> human) reflects the most recent copy.
        let (eff_actor, eff_prov, eff_bundle) = match latest_occs.get(&item.id) {
            Some((occ_actor, occ_prov)) => (
                Some(occ_actor),
                occ_prov.as_ref(),
                occ_actor.bundle_id.as_deref(),
            ),
            None => (
                actor_opt,
                prov_opt,
                item.source_app.as_ref().map(|a| a.bundle_id.as_str()),
            ),
        };
        let in_reply_to = eff_prov
            .and_then(|p| p.in_reply_to)
            .map(|id| id.to_string());
        let has_agent_bundle = eff_bundle.is_some_and(|bundle| {
            bundle
                .get(..6)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("agent."))
        });
        let is_agent_actor =
            eff_actor.is_some_and(|a| a.kind == ActorKind::Agent) || has_agent_bundle;
        let auto_copy_eligible = in_reply_to.is_none() && !is_agent_actor;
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
            in_reply_to,
            auto_copy_eligible,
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
