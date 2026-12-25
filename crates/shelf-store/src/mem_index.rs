//! SIMD-accelerated in-memory columnar search index (Structure-of-Arrays) ordered newest-first
//! by `items.recency`.
//!
//! Designed so a 25,000-clip history searches, filters, facets, and builds a daily histogram in a
//! few milliseconds with zero SQLite round-trips. Local-only [`SourceContext`] text is stored in a
//! separate arena span and is never consulted when an [`AgentPolicy`] is active.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::str::FromStr;

use memchr::memmem::Finder;
use shelf_core::{AgentPolicy, ParsedQuery, QueryTerm, fold_for_search};
use shelf_protocol::{ClipItem, CodeLanguage, ContentKind, ItemDetails, ItemId, SourceContext};

use crate::StoreError;
use crate::address::site_of;
use crate::db::{ShelfStore, lossy_text, to_i64};

const FLAG_SAVED: u8 = 1 << 0;
const FLAG_LOCAL_ONLY: u8 = 1 << 1;
const FLAG_AGENT: u8 = 1 << 2;
const FLAG_HAS_PAGE: u8 = 1 << 3;
const FLAG_AWAY: u8 = 1 << 4;
const FLAG_RECEIVED: u8 = 1 << 5;

const NONE_U8: u8 = u8::MAX;
const NONE_U16: u16 = u16::MAX;
const MS_PER_DAY: u64 = 86_400_000;
const MAX_FACET_ITEMS: usize = 8;

/// Aggregated result of a [`MemIndex::search`] call.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemSearchResult {
    /// Matching item IDs for the requested `(offset, limit)` window, newest-first.
    pub ids: Vec<ItemId>,
    /// Total number of matching items across the whole index.
    pub total_matches: usize,
    /// Oldest `updated_at_ms` among all matches.
    pub oldest_ms: Option<u64>,
    /// Newest `updated_at_ms` among all matches.
    pub newest_ms: Option<u64>,
    /// Number of matching items that are saved/starred.
    pub saved_count: usize,
    /// Top matching source apps as `(display_name, count)`.
    pub top_apps: Vec<(String, usize)>,
    /// Top matching web sites as `(site, count)`.
    pub top_sites: Vec<(String, usize)>,
    /// Top matching code languages as `(language, count)`.
    pub top_langs: Vec<(CodeLanguage, usize)>,
    /// Top matching origin devices as `(device, count)`.
    pub top_devices: Vec<(String, usize)>,
    /// Compact daily clip counts `(unix_day, count)` sorted ascending by day.
    pub day_histogram: Vec<(u32, u16)>,
}

/// Columnar (SoA) in-memory search and faceting index ordered newest-first by `recency`.
#[derive(Debug, Default, Clone)]
pub struct MemIndex {
    arena: Vec<u8>,
    ctx_arena: Vec<u8>,
    recency: Vec<i64>,
    updated_at_ms: Vec<u64>,
    ids: Vec<ItemId>,
    kinds: Vec<u8>,
    langs: Vec<u8>,
    flags: Vec<u8>,
    app_ids: Vec<u16>,
    site_ids: Vec<u16>,
    device_ids: Vec<u16>,
    text_spans: Vec<(u32, u32)>,
    ctx_spans: Vec<(u32, u32)>,
    /// Interned `(name_folded, bundle_folded)`.
    apps: Vec<(String, String)>,
    app_display: Vec<String>,
    app_lookup: HashMap<String, u16>,
    sites: Vec<String>,
    site_lookup: HashMap<String, u16>,
    devices: Vec<String>,
    device_display: Vec<String>,
    device_lookup: HashMap<String, u16>,
}

impl MemIndex {
    /// Creates an empty columnar index.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of indexed clips.
    #[must_use]
    pub fn len(&self) -> usize {
        self.ids.len()
    }

    /// Returns `true` when no clips are indexed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    /// Returns `true` when at least one indexed clip originated on another device.
    #[must_use]
    pub fn has_other_device_clips(&self) -> bool {
        self.flags.iter().any(|&f| (f & FLAG_RECEIVED) != 0)
    }

    /// Inserts or replaces a clip in recency-descending order.
    pub fn upsert(
        &mut self,
        item: &ClipItem,
        recency: i64,
        ctx: Option<&SourceContext>,
        is_away: bool,
    ) {
        self.upsert_with_origin(item, recency, ctx, is_away, false);
    }

    /// Inserts or replaces a clip in recency-descending order, including whether it originated
    /// on another device.
    pub fn upsert_with_origin(
        &mut self,
        item: &ClipItem,
        recency: i64,
        ctx: Option<&SourceContext>,
        is_away: bool,
        is_received: bool,
    ) {
        self.remove(item.id);
        let pos = self.recency.partition_point(|&r| r > recency);

        let app_id = item
            .source_app
            .as_ref()
            .map_or(NONE_U16, |app| self.intern_app(&app.bundle_id, &app.name));
        let site_opt = item.source_url.as_deref().and_then(site_of);
        let site_id = site_opt
            .as_deref()
            .map_or(NONE_U16, |s| self.intern_site(s));
        let device_id = self.intern_device(item.origin_device.as_str(), None);

        let mut flags = 0u8;
        if item.is_saved {
            flags |= FLAG_SAVED;
        }
        if item.is_local_only {
            flags |= FLAG_LOCAL_ONLY;
        }
        if item
            .source_app
            .as_ref()
            .is_some_and(|a| a.bundle_id.starts_with("agent."))
        {
            flags |= FLAG_AGENT;
        }
        if site_opt.is_some() {
            flags |= FLAG_HAS_PAGE;
        }
        if is_away {
            flags |= FLAG_AWAY;
        }
        if is_received {
            flags |= FLAG_RECEIVED;
        }

        let source_name = item.source_app.as_ref().map_or("", |a| a.name.as_str());
        let text_span = append_folded_clip(
            &mut self.arena,
            item.title.as_deref(),
            &item.search_text,
            source_name,
        );
        let ctx_span = ctx.map_or((0, 0), |c| append_folded_ctx(&mut self.ctx_arena, c));

        let lang_code = match &item.details {
            ItemDetails::Code(meta) => encode_lang(meta.language),
            _ => NONE_U8,
        };

        self.recency.insert(pos, recency);
        self.updated_at_ms.insert(pos, item.updated_at_ms);
        self.ids.insert(pos, item.id);
        self.kinds.insert(pos, encode_kind(item.kind));
        self.langs.insert(pos, lang_code);
        self.flags.insert(pos, flags);
        self.app_ids.insert(pos, app_id);
        self.site_ids.insert(pos, site_id);
        self.device_ids.insert(pos, device_id);
        self.text_spans.insert(pos, text_span);
        self.ctx_spans.insert(pos, ctx_span);
    }

    /// Removes `id` from the index if present.
    pub fn remove(&mut self, id: ItemId) {
        let Some(pos) = self.ids.iter().position(|&existing| existing == id) else {
            return;
        };
        self.recency.remove(pos);
        self.updated_at_ms.remove(pos);
        self.ids.remove(pos);
        self.kinds.remove(pos);
        self.langs.remove(pos);
        self.flags.remove(pos);
        self.app_ids.remove(pos);
        self.site_ids.remove(pos);
        self.device_ids.remove(pos);
        self.text_spans.remove(pos);
        self.ctx_spans.remove(pos);
    }

    /// Updates the saved/starred flag for `id` in place.
    pub fn set_saved(&mut self, id: ItemId, saved: bool) {
        if let Some(pos) = self.ids.iter().position(|&existing| existing == id) {
            if saved {
                self.flags[pos] |= FLAG_SAVED;
            } else {
                self.flags[pos] &= !FLAG_SAVED;
            }
        }
    }

    /// Searches, filters, facets, and builds the daily histogram across the whole index.
    #[must_use]
    pub fn search(
        &self,
        query: &ParsedQuery,
        policy: Option<&AgentPolicy>,
        limit: usize,
        offset: usize,
    ) -> MemSearchResult {
        let mut out = MemSearchResult::default();
        if query.is_unsearchable() || policy.is_some_and(|p| !p.allow_read) {
            return out;
        }

        let want_kind = query.kind.map(encode_kind);
        let want_lang = query.lang.map(encode_lang);
        let after_recency = query.after_ms.map(to_i64);
        let before_recency = query.before_ms.map(to_i64);
        let source_mask = {
            let mut mask = 0u8;
            if query.sources.web {
                mask |= FLAG_HAS_PAGE;
            }
            if query.sources.agent {
                mask |= FLAG_AGENT;
            }
            if query.sources.other_device {
                mask |= FLAG_RECEIVED;
            }
            mask
        };

        let app_needle = query.app.as_deref().map(fold_for_search);
        let app_match: Option<Vec<bool>> = app_needle.as_deref().map(|needle| {
            self.apps
                .iter()
                .map(|(name, bundle)| name.contains(needle) || bundle.contains(needle))
                .collect()
        });

        let site_needle = query.site.as_deref().map(fold_for_search);
        let site_match: Option<Vec<bool>> = site_needle.as_deref().map(|needle| {
            let dot_needle = format!(".{needle}");
            self.sites
                .iter()
                .map(|s| s.starts_with(needle) || s.contains(&dot_needle))
                .collect()
        });

        let device_needle = query.device.as_deref().map(fold_for_search);
        let device_match: Option<Vec<bool>> = device_needle
            .as_deref()
            .map(|needle| self.devices.iter().map(|d| d.contains(needle)).collect());

        let blocked_apps: Option<Vec<bool>> =
            policy
                .filter(|p| !p.blocked_bundles.is_empty())
                .map(|policy| {
                    let blocked: HashSet<String> = policy
                        .blocked_bundles
                        .iter()
                        .map(|b| b.to_ascii_lowercase())
                        .collect();
                    self.apps
                        .iter()
                        .map(|(_, bundle)| blocked.contains(bundle))
                        .collect()
                });

        let pos_needles: Vec<String> = query
            .terms
            .iter()
            .map(|term| match term {
                QueryTerm::Token(s) | QueryTerm::Phrase(s) => fold_for_search(s.trim()),
            })
            .filter(|s| !s.is_empty())
            .collect();
        let pos_finders: Vec<Finder<'_>> = pos_needles
            .iter()
            .map(|s| Finder::new(s.as_bytes()))
            .collect();

        let neg_needles: Vec<String> = query
            .excluded_terms
            .iter()
            .map(|s| fold_for_search(s.trim()))
            .filter(|s| !s.is_empty())
            .collect();
        let neg_finders: Vec<Finder<'_>> = neg_needles
            .iter()
            .map(|s| Finder::new(s.as_bytes()))
            .collect();

        let include_ctx = policy.is_none();
        let mut app_counts = vec![0usize; self.apps.len()];
        let mut site_counts = vec![0usize; self.sites.len()];
        let mut lang_counts = [0usize; 17];
        let mut device_counts = vec![0usize; self.devices.len()];
        let mut days: HashMap<u32, u16> = HashMap::new();
        let mut skipped = 0usize;

        let n = self.ids.len();
        for i in 0..n {
            let rec = self.recency[i];
            if let Some(after) = after_recency
                && rec < after
            {
                // Sorted strictly descending by recency, so no later entry can match.
                break;
            }
            if let Some(before) = before_recency
                && rec >= before
            {
                continue;
            }

            let flags = self.flags[i];
            if policy.is_some() && (flags & FLAG_LOCAL_ONLY) != 0 {
                continue;
            }
            if query.saved_only && (flags & FLAG_SAVED) == 0 {
                continue;
            }
            if query.agent_only && (flags & FLAG_AGENT) == 0 {
                continue;
            }
            if query.has_page && (flags & FLAG_HAS_PAGE) == 0 {
                continue;
            }
            if query.away_only && (flags & FLAG_AWAY) == 0 {
                continue;
            }
            if source_mask != 0 && (flags & source_mask) == 0 {
                continue;
            }
            if let Some(k) = want_kind
                && self.kinds[i] != k
            {
                continue;
            }
            if let Some(l) = want_lang
                && self.langs[i] != l
            {
                continue;
            }

            let app_id = self.app_ids[i];
            if let Some(blocked) = &blocked_apps
                && app_id != NONE_U16
                && blocked[usize::from(app_id)]
            {
                continue;
            }
            if let Some(allowed) = &app_match
                && (app_id == NONE_U16 || !allowed[usize::from(app_id)])
            {
                continue;
            }

            let site_id = self.site_ids[i];
            if let Some(allowed) = &site_match
                && (site_id == NONE_U16 || !allowed[usize::from(site_id)])
            {
                continue;
            }

            let device_id = self.device_ids[i];
            if let Some(allowed) = &device_match
                && (device_id == NONE_U16 || !allowed[usize::from(device_id)])
            {
                continue;
            }

            if !pos_finders.is_empty() || !neg_finders.is_empty() {
                let (off, len) = self.text_spans[i];
                let text_hay = &self.arena[off as usize..(off + len) as usize];
                let ctx_hay = if include_ctx {
                    let (coff, clen) = self.ctx_spans[i];
                    &self.ctx_arena[coff as usize..(coff + clen) as usize]
                } else {
                    &[]
                };
                if neg_finders.iter().any(|f| {
                    f.find(text_hay).is_some() || (!ctx_hay.is_empty() && f.find(ctx_hay).is_some())
                }) {
                    continue;
                }
                if pos_finders.iter().any(|f| {
                    f.find(text_hay).is_none() && (ctx_hay.is_empty() || f.find(ctx_hay).is_none())
                }) {
                    continue;
                }
            }

            out.total_matches += 1;
            let ts = self.updated_at_ms[i];
            out.newest_ms = Some(out.newest_ms.map_or(ts, |cur| cur.max(ts)));
            out.oldest_ms = Some(out.oldest_ms.map_or(ts, |cur| cur.min(ts)));
            if (flags & FLAG_SAVED) != 0 {
                out.saved_count += 1;
            }
            if app_id != NONE_U16 {
                app_counts[usize::from(app_id)] += 1;
            }
            if site_id != NONE_U16 {
                site_counts[usize::from(site_id)] += 1;
            }
            let lang = self.langs[i];
            if usize::from(lang) < lang_counts.len() {
                lang_counts[usize::from(lang)] += 1;
            }
            if device_id != NONE_U16 {
                device_counts[usize::from(device_id)] += 1;
            }
            let day = u32::try_from(ts / MS_PER_DAY).unwrap_or(0);
            let slot = days.entry(day).or_insert(0);
            *slot = slot.saturating_add(1);

            if out.ids.len() < limit {
                if skipped < offset {
                    skipped += 1;
                } else {
                    out.ids.push(self.ids[i]);
                }
            }
        }

        out.top_apps = top_string_counts(&app_counts, &self.app_display);
        out.top_sites = top_string_counts(&site_counts, &self.sites);
        out.top_devices = top_string_counts(&device_counts, &self.device_display);

        let mut langs_vec: Vec<(CodeLanguage, usize)> = lang_counts
            .iter()
            .enumerate()
            .filter_map(|(idx, &count)| {
                if count > 0 {
                    decode_lang(idx as u8).map(|l| (l, count))
                } else {
                    None
                }
            })
            .collect();
        langs_vec.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.as_str().cmp(b.0.as_str())));
        langs_vec.truncate(MAX_FACET_ITEMS);
        out.top_langs = langs_vec;

        let mut hist: Vec<(u32, u16)> = days.into_iter().collect();
        hist.sort_unstable_by_key(|&(day, _)| day);
        out.day_histogram = hist;
        out
    }

    fn intern_app(&mut self, bundle_id: &str, name: &str) -> u16 {
        let bundle_folded = fold_for_search(bundle_id);
        if let Some(&id) = self.app_lookup.get(&bundle_folded) {
            return id;
        }
        let Ok(id) = u16::try_from(self.apps.len()) else {
            return NONE_U16;
        };
        if id == NONE_U16 {
            return NONE_U16;
        }
        let display = if name.is_empty() { bundle_id } else { name };
        self.apps
            .push((fold_for_search(display), bundle_folded.clone()));
        self.app_display.push(display.to_owned());
        self.app_lookup.insert(bundle_folded, id);
        id
    }

    fn intern_site(&mut self, site: &str) -> u16 {
        let folded = site.to_ascii_lowercase();
        if let Some(&id) = self.site_lookup.get(&folded) {
            return id;
        }
        let Ok(id) = u16::try_from(self.sites.len()) else {
            return NONE_U16;
        };
        if id == NONE_U16 {
            return NONE_U16;
        }
        self.sites.push(folded.clone());
        self.site_lookup.insert(folded, id);
        id
    }

    fn intern_device(&mut self, device_id: &str, peer_name: Option<&str>) -> u16 {
        let key = fold_for_search(device_id);
        if let Some(&id) = self.device_lookup.get(&key) {
            return id;
        }
        let Ok(id) = u16::try_from(self.devices.len()) else {
            return NONE_U16;
        };
        if id == NONE_U16 {
            return NONE_U16;
        }
        let searchable = match peer_name {
            Some(name) if !name.is_empty() => format!("{key}\n{}", fold_for_search(name)),
            _ => key.clone(),
        };
        let display = peer_name
            .filter(|n| !n.is_empty())
            .unwrap_or(device_id)
            .to_owned();
        self.devices.push(searchable);
        self.device_display.push(display);
        self.device_lookup.insert(key, id);
        id
    }
}

impl ShelfStore {
    /// Builds an in-memory columnar [`MemIndex`] for all active (non-deleted) items in one
    /// sequential SQLite pass.
    pub fn build_mem_index(&self) -> Result<MemIndex, StoreError> {
        let mut peer_names: HashMap<String, String> = HashMap::new();
        {
            let mut stmt = self
                .conn
                .prepare("SELECT endpoint_id, name FROM sync_peers")?;
            let rows = stmt.query_map([], |r| Ok((lossy_text(r, 0)?, lossy_text(r, 1)?)))?;
            for row in rows {
                let (endpoint, name) = row?;
                peer_names.insert(endpoint, name);
            }
        }

        let mut blob_ref_counts: HashMap<i64, usize> = HashMap::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT item_seq, count(*) FROM blob_refs WHERE role = 0 GROUP BY item_seq",
            )?;
            let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?;
            for row in rows {
                let (seq, count) = row?;
                blob_ref_counts.insert(seq, usize::try_from(count).unwrap_or(0));
            }
        }

        let mut fetched_files: HashSet<String> = HashSet::new();
        {
            let mut stmt = self
                .conn
                .prepare("SELECT DISTINCT item_id FROM fetched_files")?;
            let rows = stmt.query_map([], |r| lossy_text(r, 0))?;
            for row in rows {
                fetched_files.insert(row?);
            }
        }

        let mut idx = MemIndex::new();
        let mut stmt = self.conn.prepare(
            "SELECT i.seq, i.id, i.recency, i.updated_at_ms, i.kind, i.lang, i.is_saved,
                    i.is_local_only, i.source_bundle_id, a.name, i.site, i.origin_device,
                    i.title, i.search_text, i.received, i.representations_json
             FROM items i
             LEFT JOIN apps a ON a.bundle_id = i.source_bundle_id
             WHERE i.deleted_at_ms IS NULL AND i.recency IS NOT NULL
             ORDER BY i.recency DESC",
        )?;
        let rows = stmt.query_map([], |r| {
            let seq: i64 = r.get(0)?;
            let id_str = lossy_text(r, 1)?;
            let recency: i64 = r.get(2)?;
            let updated_at_ms = u64::try_from(r.get::<_, i64>(3)?).unwrap_or(0);
            let kind_str = lossy_text(r, 4)?;
            let lang_str: Option<String> = r.get(5)?;
            let is_saved: bool = r.get::<_, i64>(6)? != 0;
            let is_local_only: bool = r.get::<_, i64>(7)? != 0;
            let bundle_id: Option<String> = r.get(8)?;
            let app_name: Option<String> = r.get(9)?;
            let site: Option<String> = r.get(10)?;
            let origin_device = lossy_text(r, 11)?;
            let title: Option<String> = r.get(12)?;
            let search_text = lossy_text(r, 13)?;
            let received: bool = r.get::<_, i64>(14)? != 0;
            let reps_json = lossy_text(r, 15)?;
            Ok((
                seq,
                id_str,
                recency,
                updated_at_ms,
                kind_str,
                lang_str,
                is_saved,
                is_local_only,
                bundle_id,
                app_name,
                site,
                origin_device,
                title,
                search_text,
                received,
                reps_json,
            ))
        })?;

        for row in rows {
            let (
                seq,
                id_str,
                recency,
                updated_at_ms,
                kind_str,
                lang_str,
                is_saved,
                is_local_only,
                bundle_id,
                app_name,
                site,
                origin_device,
                title,
                search_text,
                received,
                reps_json,
            ) = row?;
            let id = crate::db::item_id_or_digest(&id_str);
            let kind = ContentKind::from_str(&kind_str).map_or(NONE_U8, encode_kind);
            let lang = lang_str
                .as_deref()
                .and_then(|l| CodeLanguage::from_str(l).ok())
                .map_or(NONE_U8, encode_lang);

            let ref_count = blob_ref_counts.get(&seq).copied().unwrap_or(0);
            let is_away = if received && kind_str == "file" && !fetched_files.contains(&id_str) {
                true
            } else if reps_json != "[]" && !reps_json.is_empty() {
                let rep_count = reps_json.matches("\"uti\"").count();
                let source_url_count = reps_json.matches("\"org.chromium.source-url\"").count();
                ref_count < rep_count.saturating_sub(source_url_count)
            } else {
                false
            };

            let app_id = bundle_id.as_deref().map_or(NONE_U16, |bundle| {
                let display = app_name.as_deref().unwrap_or(bundle);
                idx.intern_app(bundle, display)
            });
            let site_id = site.as_deref().map_or(NONE_U16, |s| idx.intern_site(s));
            let peer_name = peer_names.get(&origin_device).map(String::as_str);
            let device_id = idx.intern_device(&origin_device, peer_name);

            let mut flags = 0u8;
            if is_saved {
                flags |= FLAG_SAVED;
            }
            if is_local_only {
                flags |= FLAG_LOCAL_ONLY;
            }
            if bundle_id
                .as_deref()
                .is_some_and(|b| b.starts_with("agent."))
            {
                flags |= FLAG_AGENT;
            }
            if site.is_some() {
                flags |= FLAG_HAS_PAGE;
            }
            if is_away {
                flags |= FLAG_AWAY;
            }
            if received {
                flags |= FLAG_RECEIVED;
            }

            let source_name = app_name.as_deref().unwrap_or("");
            let text_span =
                append_folded_clip(&mut idx.arena, title.as_deref(), &search_text, source_name);

            idx.recency.push(recency);
            idx.updated_at_ms.push(updated_at_ms);
            idx.ids.push(id);
            idx.kinds.push(kind);
            idx.langs.push(lang);
            idx.flags.push(flags);
            idx.app_ids.push(app_id);
            idx.site_ids.push(site_id);
            idx.device_ids.push(device_id);
            idx.text_spans.push(text_span);
            idx.ctx_spans.push((0, 0));
        }

        Ok(idx)
    }
}

/// Returns merged, valid UTF-8 byte ranges in `text` matching any query term (case- and
/// diacritic-insensitive) for UI match highlighting.
#[must_use]
pub fn highlight_ranges(text: &str, terms: &[String]) -> Vec<Range<usize>> {
    if text.is_empty() || terms.is_empty() {
        return Vec::new();
    }
    let folded_terms: Vec<String> = terms
        .iter()
        .map(|t| fold_for_search(t.trim()))
        .filter(|t| !t.is_empty())
        .collect();
    if folded_terms.is_empty() {
        return Vec::new();
    }

    let (folded, starts, ends) = fold_with_offsets(text);
    let hay = folded.as_bytes();
    let mut raw: Vec<Range<usize>> = Vec::new();
    for term in &folded_terms {
        let needle = term.as_bytes();
        let finder = Finder::new(needle);
        for pos in finder.find_iter(hay) {
            let end_pos = pos + needle.len();
            if end_pos > 0 && end_pos <= ends.len() {
                raw.push(starts[pos]..ends[end_pos - 1]);
            }
        }
    }
    if raw.len() <= 1 {
        return raw;
    }
    raw.sort_unstable_by_key(|r| (r.start, r.end));
    let mut merged = Vec::with_capacity(raw.len());
    let mut current = raw[0].clone();
    for next in raw.into_iter().skip(1) {
        if next.start <= current.end {
            current.end = current.end.max(next.end);
        } else {
            merged.push(current);
            current = next;
        }
    }
    merged.push(current);
    merged
}

fn fold_with_offsets(text: &str) -> (String, Vec<usize>, Vec<usize>) {
    if text.is_ascii() {
        let folded = text.to_ascii_lowercase();
        let starts: Vec<usize> = (0..text.len()).collect();
        let ends: Vec<usize> = (1..=text.len()).collect();
        return (folded, starts, ends);
    }
    let mut folded = String::with_capacity(text.len());
    let mut starts = Vec::with_capacity(text.len());
    let mut ends = Vec::with_capacity(text.len());
    for (orig_start, ch) in text.char_indices() {
        let orig_end = orig_start + ch.len_utf8();
        if ('\u{0300}'..='\u{036f}').contains(&ch) {
            // Attach combining marks to the preceding folded character span so highlights never
            // split a decomposed grapheme or produce invalid boundaries.
            if let Some(last_end) = ends.last_mut() {
                *last_end = orig_end;
            }
            continue;
        }
        let mut buf = [0u8; 4];
        let s = ch.encode_utf8(&mut buf);
        let piece = fold_for_search(s);
        let piece_len = piece.len();
        folded.push_str(&piece);
        for _ in 0..piece_len {
            starts.push(orig_start);
            ends.push(orig_end);
        }
    }
    (folded, starts, ends)
}

fn append_folded_clip(
    arena: &mut Vec<u8>,
    title: Option<&str>,
    search_text: &str,
    source_name: &str,
) -> (u32, u32) {
    let start = u32::try_from(arena.len()).unwrap_or(u32::MAX);
    if let Some(t) = title
        && !t.is_empty()
    {
        arena.extend_from_slice(fold_for_search(t).as_bytes());
        arena.push(b'\n');
    }
    if !search_text.is_empty() {
        arena.extend_from_slice(fold_for_search(search_text).as_bytes());
        arena.push(b'\n');
    }
    if !source_name.is_empty() {
        arena.extend_from_slice(fold_for_search(source_name).as_bytes());
    }
    let len = u32::try_from(arena.len())
        .unwrap_or(u32::MAX)
        .saturating_sub(start);
    (start, len)
}

fn append_folded_ctx(arena: &mut Vec<u8>, ctx: &SourceContext) -> (u32, u32) {
    let start = u32::try_from(arena.len()).unwrap_or(u32::MAX);
    for field in [
        ctx.window_title.as_deref(),
        ctx.document_path.as_deref(),
        ctx.git_repo.as_deref(),
        ctx.git_branch.as_deref(),
        ctx.page_title.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        if !field.is_empty() {
            arena.extend_from_slice(fold_for_search(field).as_bytes());
            arena.push(b'\n');
        }
    }
    let len = u32::try_from(arena.len())
        .unwrap_or(u32::MAX)
        .saturating_sub(start);
    (start, len)
}

fn top_string_counts(counts: &[usize], labels: &[String]) -> Vec<(String, usize)> {
    let mut pairs: Vec<(String, usize)> = counts
        .iter()
        .enumerate()
        .filter(|&(_, &c)| c > 0)
        .map(|(i, &c)| (labels[i].clone(), c))
        .collect();
    pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    pairs.truncate(MAX_FACET_ITEMS);
    pairs
}

const fn encode_kind(kind: ContentKind) -> u8 {
    match kind {
        ContentKind::Text => 0,
        ContentKind::Code => 1,
        ContentKind::Link => 2,
        ContentKind::Image => 3,
        ContentKind::File => 4,
        ContentKind::Colour => 5,
    }
}

const fn encode_lang(lang: CodeLanguage) -> u8 {
    match lang {
        CodeLanguage::Rust => 0,
        CodeLanguage::TypeScript => 1,
        CodeLanguage::JavaScript => 2,
        CodeLanguage::Python => 3,
        CodeLanguage::Swift => 4,
        CodeLanguage::Go => 5,
        CodeLanguage::Sql => 6,
        CodeLanguage::Json => 7,
        CodeLanguage::Yaml => 8,
        CodeLanguage::Toml => 9,
        CodeLanguage::Shell => 10,
        CodeLanguage::Diff => 11,
        CodeLanguage::Html => 12,
        CodeLanguage::Css => 13,
        CodeLanguage::Markdown => 14,
        CodeLanguage::StackTrace => 15,
        CodeLanguage::Generic => 16,
    }
}

const fn decode_lang(code: u8) -> Option<CodeLanguage> {
    match code {
        0 => Some(CodeLanguage::Rust),
        1 => Some(CodeLanguage::TypeScript),
        2 => Some(CodeLanguage::JavaScript),
        3 => Some(CodeLanguage::Python),
        4 => Some(CodeLanguage::Swift),
        5 => Some(CodeLanguage::Go),
        6 => Some(CodeLanguage::Sql),
        7 => Some(CodeLanguage::Json),
        8 => Some(CodeLanguage::Yaml),
        9 => Some(CodeLanguage::Toml),
        10 => Some(CodeLanguage::Shell),
        11 => Some(CodeLanguage::Diff),
        12 => Some(CodeLanguage::Html),
        13 => Some(CodeLanguage::Css),
        14 => Some(CodeLanguage::Markdown),
        15 => Some(CodeLanguage::StackTrace),
        16 => Some(CodeLanguage::Generic),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::IngestSourceApp;
    use crate::tests::{capture, capture_local_only, open, rep, text};
    use shelf_core::{Clock, FakeClock};
    use shelf_protocol::{ClipEvent, ClipEventKind, DeviceId, Hlc, SyncOp, SyncOpKind};

    fn app(bundle_id: &str, name: &str) -> IngestSourceApp {
        IngestSourceApp {
            bundle_id: bundle_id.into(),
            name: name.into(),
            accent_argb: None,
            icon_png: None,
        }
    }

    #[test]
    fn mem_index_matches_sql_search_across_all_filters() {
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_586_000_000);
        let mut store = open(dir.path(), "macbook");

        let rust_code = "use std::collections::HashMap;\n\npub fn main() -> Result<(), Box<dyn std::error::Error>> {\n    let mut map = HashMap::new();\n    map.insert(\"k\", 42);\n    println!(\"{map:?}\");\n    Ok(())\n}\n";
        let py_code = "import os\n\ndef greet(name: str) -> str:\n    return f\"hello {name}\"\n\nif __name__ == \"__main__\":\n    print(greet(os.environ.get(\"USER\", \"world\")))\n";
        let zed = app("dev.zed.Zed", "Zed");
        let chrome = app("com.google.Chrome", "Chrome");
        let agent = app("agent.claude", "Claude");

        let c_rust = capture(&mut store, &[vec![text(rust_code)]], Some(&zed), &clock);
        clock.advance(86_400_000);
        let c_py = capture(&mut store, &[vec![text(py_code)]], Some(&zed), &clock);
        clock.advance(86_400_000);
        let c_web = capture(
            &mut store,
            &[vec![
                text("café latte notes"),
                rep("org.chromium.source-url", "https://gist.github.com/abc"),
            ]],
            Some(&chrome),
            &clock,
        );
        clock.advance(86_400_000);
        let c_agent = capture(
            &mut store,
            &[vec![text("agent generated draft")]],
            Some(&agent),
            &clock,
        );
        clock.advance(1_000);
        let c_local = capture_local_only(&mut store, "secret private note", &clock);
        store.set_saved(c_rust.id, true, &clock).unwrap();

        // Add a remote clip from another device whose blob is not present here.
        let mut remote_clip = c_web.clone();
        remote_clip.id = ItemId::from_unix_ms(clock.advance(1_000), [0xCC; 10]);
        remote_clip.origin_device = DeviceId::new("linux-desk");
        remote_clip.updated_at_ms = clock.now_unix_ms();
        remote_clip.search_text = "remote unfetched clip".into();
        remote_clip.preview_text = "remote unfetched clip".into();
        remote_clip.source_url = None;
        let op = SyncOp {
            op_id: ItemId::from_unix_ms(clock.now_unix_ms(), [0xDD; 10]),
            hlc: Hlc::new(clock.now_unix_ms(), 0, DeviceId::new("linux-desk")),
            item_id: remote_clip.id,
            kind: SyncOpKind::InsertItem {
                item: Box::new(remote_clip),
            },
        };
        store.apply_remote_sync_op(&op, &clock).unwrap();

        let idx = store.build_mem_index().unwrap();
        assert_eq!(idx.len(), 6);

        let queries = [
            "",
            "type:code",
            "lang:rust",
            "lang:python",
            "app:zed",
            "site:github.com",
            "has:page",
            "is:saved",
            "from:agent",
            "device:linux",
            "is:away",
            "cafe",
            "café",
            "\"agent generated\"",
            "type:code -python",
            "nonexistenttoken",
        ];
        for raw_q in queries {
            let q = ParsedQuery::parse(raw_q);
            let sql_ids: Vec<ItemId> = store
                .search(&q, 50, 0)
                .unwrap()
                .items
                .into_iter()
                .map(|i| i.id)
                .collect();
            let mem = idx.search(&q, None, 50, 0);
            assert_eq!(mem.ids, sql_ids, "parity mismatch for {raw_q:?}");
            assert_eq!(
                mem.total_matches,
                sql_ids.len(),
                "count mismatch for {raw_q:?}"
            );
        }
        assert_eq!(
            idx.search(&ParsedQuery::parse("lang:rust"), None, 10, 0)
                .ids,
            vec![c_rust.id]
        );
        assert_eq!(
            idx.search(&ParsedQuery::parse("lang:python"), None, 10, 0)
                .ids,
            vec![c_py.id]
        );

        // Agent policy excludes local-only and blocked bundles.
        let policy = AgentPolicy {
            blocked_bundles: ["com.google.chrome".to_owned()].into(),
            ..Default::default()
        };
        let q = ParsedQuery::default();
        let sql_agent: Vec<ItemId> = store
            .search_for_agent(&q, &policy, 50, 0)
            .unwrap()
            .items
            .into_iter()
            .map(|i| i.id)
            .collect();
        let mem_agent = idx.search(&q, Some(&policy), 50, 0);
        assert_eq!(mem_agent.ids, sql_agent);
        assert!(!mem_agent.ids.contains(&c_local.id));
        assert!(!mem_agent.ids.contains(&c_web.id));
        assert!(mem_agent.ids.contains(&c_agent.id));
        assert!(mem_agent.ids.contains(&c_py.id));

        // Facets and day histogram are populated.
        let all = idx.search(&ParsedQuery::default(), None, 50, 0);
        assert_eq!(all.saved_count, 1);
        assert!(all.oldest_ms <= all.newest_ms);
        assert!(!all.top_apps.is_empty());
        assert!(!all.top_sites.is_empty());
        assert!(!all.top_langs.is_empty());
        assert!(!all.top_devices.is_empty());
        assert!(!all.day_histogram.is_empty());

        // Context is searchable for user queries but never exposed under AgentPolicy.
        let mut idx_ctx = idx;
        let ctx = SourceContext {
            window_title: Some("secret-window-needle".into()),
            git_repo: Some("shelf".into()),
            git_branch: Some("main".into()),
            ..Default::default()
        };
        let c_rust_saved = store.get_item(c_rust.id).unwrap().unwrap();
        idx_ctx.upsert(
            &c_rust_saved,
            to_i64(c_rust_saved.updated_at_ms),
            Some(&ctx),
            false,
        );
        assert_eq!(
            idx_ctx
                .search(&ParsedQuery::parse("secret-window-needle"), None, 10, 0)
                .ids,
            vec![c_rust.id]
        );
        assert!(
            idx_ctx
                .search(
                    &ParsedQuery::parse("secret-window-needle"),
                    Some(&AgentPolicy::default()),
                    10,
                    0
                )
                .ids
                .is_empty()
        );

        // Incremental mutations: set_saved and remove.
        idx_ctx.set_saved(c_py.id, true);
        assert_eq!(
            idx_ctx
                .search(&ParsedQuery::parse("is:saved"), None, 10, 0)
                .total_matches,
            2
        );
        idx_ctx.remove(c_rust.id);
        assert_eq!(
            idx_ctx
                .search(&ParsedQuery::parse("is:saved"), None, 10, 0)
                .total_matches,
            1
        );

        // Also verify context + trail APIs clean up on erase.
        store.set_item_context(c_rust.id, &ctx).unwrap();
        assert_eq!(
            store.get_item_context(c_rust.id).unwrap(),
            Some(ctx.clone())
        );
        let batch = store.get_item_contexts(&[c_rust.id, c_py.id]).unwrap();
        assert_eq!(batch.len(), 1);
        assert_eq!(batch.get(&c_rust.id), Some(&ctx));

        store
            .record_event(&ClipEvent {
                at_ms: clock.now_unix_ms(),
                item_id: Some(c_rust.id),
                kind: ClipEventKind::Pasted,
                app_bundle_id: Some("dev.zed.Zed".into()),
                app_name: Some("Zed".into()),
                detail: None,
            })
            .unwrap();
        let trail = store.item_trail(c_rust.id).unwrap();
        assert_eq!(trail.paste_count, 1);
        assert_eq!(trail.recent_targets, vec!["Zed"]);
        assert_eq!(store.recent_events(10).unwrap().len(), 1);

        let report = store.erase_item(c_rust.id, &clock).unwrap();
        assert_eq!((report.erased, report.unfinished), (1, None));
        assert_eq!(store.get_item_context(c_rust.id).unwrap(), None);
        assert_eq!(store.item_trail(c_rust.id).unwrap().paste_count, 0);
        assert!(store.recent_events(10).unwrap().is_empty());
        store.clear_events().unwrap();
    }

    #[test]
    fn highlight_ranges_handles_ascii_diacritics_combining_and_overlaps() {
        let ranges = highlight_ranges("Café cafe\u{0301} COFFEE", &["cafe".into(), "af".into()]);
        assert_eq!(ranges.len(), 2);
        assert_eq!(&"Café cafe\u{0301} COFFEE"[ranges[0].clone()], "Café");
        assert_eq!(
            &"Café cafe\u{0301} COFFEE"[ranges[1].clone()],
            "cafe\u{0301}"
        );

        // Expansion: 'ß' folds to 'ss'.
        let german = "Straße und Strasse";
        let g_ranges = highlight_ranges(german, &["strasse".into()]);
        assert_eq!(g_ranges.len(), 2);
        assert_eq!(&german[g_ranges[0].clone()], "Straße");
        assert_eq!(&german[g_ranges[1].clone()], "Strasse");
    }

    #[test]
    fn source_filter_unions_and_quoted_app_match_sqlite() {
        use shelf_core::SourceFilter;

        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_586_000_000);
        let mut store = open(dir.path(), "macbook");

        let brave = app("com.brave.Browser", "Brave Browser");
        let agent = app("agent.claude", "Claude");

        let t0 = clock.now_unix_ms();
        let c_plain = capture(&mut store, &[vec![text("plain local clip")]], None, &clock);
        clock.advance(1_000);
        let c_web = capture(
            &mut store,
            &[vec![
                text("brave web clip"),
                rep("org.chromium.source-url", "https://example.com/docs"),
            ]],
            Some(&brave),
            &clock,
        );
        let t_after_web = clock.advance(1_000);
        let c_agent = capture(
            &mut store,
            &[vec![text("agent clip")]],
            Some(&agent),
            &clock,
        );
        clock.advance(1_000);
        let mut remote_clip = c_plain.clone();
        remote_clip.id = ItemId::from_unix_ms(clock.now_unix_ms(), [0xEE; 10]);
        remote_clip.origin_device = DeviceId::new("linux-desk");
        remote_clip.updated_at_ms = clock.now_unix_ms();
        remote_clip.search_text = "other device clip".into();
        remote_clip.preview_text = "other device clip".into();
        remote_clip.source_url = None;
        remote_clip.source_app = None;
        let op = SyncOp {
            op_id: ItemId::from_unix_ms(clock.now_unix_ms(), [0xEF; 10]),
            hlc: Hlc::new(clock.now_unix_ms(), 0, DeviceId::new("linux-desk")),
            item_id: remote_clip.id,
            kind: SyncOpKind::InsertItem {
                item: Box::new(remote_clip.clone()),
            },
        };
        store.apply_remote_sync_op(&op, &clock).unwrap();

        let idx = store.build_mem_index().unwrap();
        assert!(idx.has_other_device_clips());

        // Union of web OR agent (not empty intersection).
        let web_or_agent = ParsedQuery {
            sources: SourceFilter {
                web: true,
                agent: true,
                other_device: false,
            },
            ..Default::default()
        };
        let sql_wa: Vec<ItemId> = store
            .search(&web_or_agent, 50, 0)
            .unwrap()
            .items
            .into_iter()
            .map(|i| i.id)
            .collect();
        let mem_wa = idx.search(&web_or_agent, None, 50, 0).ids;
        assert_eq!(mem_wa, sql_wa);
        assert_eq!(mem_wa, vec![c_agent.id, c_web.id]);

        // Union of web OR agent OR other_device.
        let all_sources = ParsedQuery {
            sources: SourceFilter {
                web: true,
                agent: true,
                other_device: true,
            },
            ..Default::default()
        };
        let sql_all: Vec<ItemId> = store
            .search(&all_sources, 50, 0)
            .unwrap()
            .items
            .into_iter()
            .map(|i| i.id)
            .collect();
        let mem_all = idx.search(&all_sources, None, 50, 0).ids;
        assert_eq!(mem_all, sql_all);
        assert_eq!(mem_all, vec![remote_clip.id, c_agent.id, c_web.id]);
        assert!(!mem_all.contains(&c_plain.id));

        // Time AND (Web OR Agent OR OtherDevice).
        let timed = ParsedQuery {
            after_ms: Some(t_after_web),
            sources: all_sources.sources,
            ..Default::default()
        };
        assert!(t0 < t_after_web);
        let sql_timed: Vec<ItemId> = store
            .search(&timed, 50, 0)
            .unwrap()
            .items
            .into_iter()
            .map(|i| i.id)
            .collect();
        let mem_timed = idx.search(&timed, None, 50, 0).ids;
        assert_eq!(mem_timed, sql_timed);
        assert_eq!(mem_timed, vec![remote_clip.id, c_agent.id]);

        // Quoted app name with spaces matches cleanly in both MemIndex and SQLite.
        let app_q = ParsedQuery::parse(r#"app:"Brave Browser""#);
        assert_eq!(app_q.app.as_deref(), Some("brave browser"));
        let sql_app: Vec<ItemId> = store
            .search(&app_q, 50, 0)
            .unwrap()
            .items
            .into_iter()
            .map(|i| i.id)
            .collect();
        let mem_app = idx.search(&app_q, None, 50, 0).ids;
        assert_eq!(mem_app, sql_app);
        assert_eq!(mem_app, vec![c_web.id]);

        // Inline from:other / is:other matches received clips in both.
        for raw in ["from:other", "is:other"] {
            let q = ParsedQuery::parse(raw);
            let sql_ids: Vec<ItemId> = store
                .search(&q, 50, 0)
                .unwrap()
                .items
                .into_iter()
                .map(|i| i.id)
                .collect();
            let mem_ids = idx.search(&q, None, 50, 0).ids;
            assert_eq!(mem_ids, sql_ids, "parity mismatch for {raw}");
            assert_eq!(mem_ids, vec![remote_clip.id]);
        }

        // has_other_device_clips reflects upsert_with_origin and stays false without received clips.
        let mut inc = MemIndex::new();
        assert!(!inc.has_other_device_clips());
        inc.upsert(&c_plain, to_i64(c_plain.updated_at_ms), None, false);
        assert!(!inc.has_other_device_clips());
        inc.upsert_with_origin(
            &remote_clip,
            to_i64(remote_clip.updated_at_ms),
            None,
            true,
            true,
        );
        assert!(inc.has_other_device_clips());
    }

    #[test]
    fn mem_index_search_is_fast_on_25k_items() {
        let mut idx = MemIndex::new();
        let base_ms = 1_766_586_000_000u64;
        for i in 0..25_000u64 {
            let ms = base_ms + i * 1_000;
            let body = if i % 250 == 0 {
                format!("invoice reconciliation needle {i}")
            } else {
                format!("ordinary clipboard entry number {i}")
            };
            let cls = shelf_core::classify_text(&body);
            let item = ClipItem {
                id: ItemId::from_unix_ms(ms, (i as u128).to_be_bytes()[6..16].try_into().unwrap()),
                created_at_ms: ms,
                updated_at_ms: ms,
                origin_device: DeviceId::new("mac"),
                kind: cls.kind,
                details: cls.details,
                title: cls.title,
                preview_text: cls.preview_text,
                search_text: cls.search_text,
                content_hash: shelf_core::hash_bytes(body.as_bytes()),
                source_app: None,
                source_url: None,
                representations: Vec::new(),
                is_saved: i % 100 == 0,
                is_local_only: false,
                deleted_at_ms: None,
            };
            // Push directly in descending order to build quickly for the speed test.
            let span =
                append_folded_clip(&mut idx.arena, item.title.as_deref(), &item.search_text, "");
            idx.recency.push(i64::MAX - i as i64);
            idx.updated_at_ms.push(ms);
            idx.ids.push(item.id);
            idx.kinds.push(encode_kind(item.kind));
            idx.langs.push(NONE_U8);
            idx.flags.push(if item.is_saved { FLAG_SAVED } else { 0 });
            idx.app_ids.push(NONE_U16);
            idx.site_ids.push(NONE_U16);
            idx.device_ids.push(0);
            idx.text_spans.push(span);
            idx.ctx_spans.push((0, 0));
        }
        idx.devices.push("mac".into());
        idx.device_display.push("mac".into());
        idx.device_lookup.insert("mac".into(), 0);

        #[expect(
            clippy::disallowed_methods,
            reason = "test benchmark measuring wall-clock search latency"
        )]
        let started = std::time::Instant::now();
        let res = idx.search(&ParsedQuery::parse("needle"), None, 60, 0);
        let elapsed = started.elapsed();
        assert_eq!(res.total_matches, 100);
        assert_eq!(res.ids.len(), 60);
        assert!(elapsed.as_millis() < 200, "search took {elapsed:?}");
    }
}
