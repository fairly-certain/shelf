//! Newest-first search over the whole history.

use rusqlite::types::Value as SqlValue;
use rusqlite::{StatementStatus, params, params_from_iter};
use shelf_core::{AgentPolicy, Clock, LocalTime, ParsedQuery};
use shelf_protocol::{ClipItem, ContentKind, ItemPresence};

use crate::StoreError;
use crate::db::{ITEM_COLUMNS, ShelfStore, row_to_clip_item, to_i64};

/// Where a page of results ended. Opaque: pass it to [`ShelfStore::search_after`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchCursor(i64);

impl SearchCursor {
    /// Encodes this cursor into an opaque URL-safe string token for CLI and MCP pagination.
    #[must_use]
    pub fn encode(&self) -> String {
        format!("c1_{:016x}", self.0.cast_unsigned())
    }

    /// Decodes an opaque token previously returned by [`Self::encode`].
    #[must_use]
    pub fn decode(token: &str) -> Option<Self> {
        let hex = token.trim().strip_prefix("c1_")?;
        if hex.len() != 16 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        u64::from_str_radix(hex, 16)
            .ok()
            .map(|bits| Self(bits.cast_signed()))
    }
}

/// One page of results, most recently used first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchPage {
    pub items: Vec<ClipItem>,
    /// Where the next page starts, or `None` when this was the last one.
    pub next: Option<SearchCursor>,
}

/// A moment as it reads in this machine's time zone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WallTime {
    pub year: u32,
    /// From 1.
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    /// Counts days, so that two of these can be compared. A multiple of seven is a Saturday.
    pub day_number: u32,
}

/// What SQLite did to produce one page. The same on a busy machine as on a quiet one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchWork {
    /// Rows on the page.
    pub rows: usize,
    /// Virtual machine steps. They grow with every row looked at, kept or not.
    pub steps: i32,
    pub sorts: i32,
}

/// Maximum number of live saved clips for which `saved_only` + FTS probes `items_fts` per saved
/// row instead of scanning all FTS postings. Above this cap, scanning FTS with
/// `idx_items_saved_recency` avoids repeated virtual-table setup overhead.
const SAVED_EXISTS_MAX: usize = 256;

enum Start {
    Offset(usize),
    After(SearchCursor),
}

impl ShelfStore {
    /// Parses what a person typed, reading `after:` and `before:` in this machine's time zone.
    pub fn parse_query(&self, input: &str, clock: &dyn Clock) -> Result<ParsedQuery, StoreError> {
        // SQLite already knows the system's time zone rules, so no date library is needed.
        let mut stmt = self.conn.prepare_cached(
            "SELECT unixepoch(?1, 'unixepoch', 'localtime') - unixepoch(?1, 'unixepoch')",
        )?;
        let stmt = std::cell::RefCell::new(&mut stmt);
        let offset = |unix_s: i64| -> i64 {
            stmt.borrow_mut()
                .query_row(params![unix_s], |r| r.get(0))
                .unwrap_or(0)
        };
        Ok(ParsedQuery::parse_local(
            input,
            &LocalTime {
                now_ms: clock.now_unix_ms(),
                utc_offset_at: &offset,
            },
        ))
    }

    /// What a clock and a calendar here said at `unix_ms`.
    pub fn local_time(&self, unix_ms: u64) -> Result<WallTime, StoreError> {
        let text: String = self
            .conn
            .prepare_cached(
                "SELECT strftime('%Y %m %d %H %M ', ?1, 'unixepoch', 'localtime')
                     || CAST(julianday(?1, 'unixepoch', 'localtime', 'start of day') - 1721059.5
                         AS INTEGER)",
            )?
            .query_row(params![to_i64(unix_ms / 1_000)], |r| r.get(0))?;
        let mut parts = text.split(' ').map(|part| part.parse().unwrap_or(0));
        let mut next = || parts.next().unwrap_or(0);
        Ok(WallTime {
            year: next(),
            month: next(),
            day: next(),
            hour: next(),
            minute: next(),
            day_number: next(),
        })
    }

    /// Finds up to `limit` clips, most recently used first, skipping the first `offset`.
    ///
    /// To show a long list, keep [`SearchPage::next`] and call [`Self::search_after`]: that costs
    /// the same at any depth and does not repeat or miss clips when new ones arrive.
    pub fn search(
        &self,
        query: &ParsedQuery,
        limit: usize,
        offset: usize,
    ) -> Result<SearchPage, StoreError> {
        self.search_from(query, None, limit, &Start::Offset(offset))
    }

    /// Finds the next `limit` clips after an earlier page of the same query.
    pub fn search_after(
        &self,
        query: &ParsedQuery,
        limit: usize,
        cursor: SearchCursor,
    ) -> Result<SearchPage, StoreError> {
        self.search_from(query, None, limit, &Start::After(cursor))
    }

    /// Keyset-paginated search starting strictly after `cursor` (or from the top when `None`).
    /// Concurrent inserts newer than `cursor` never skip or duplicate items on subsequent pages.
    pub fn search_page_after_cursor(
        &self,
        query: &ParsedQuery,
        limit: usize,
        cursor: Option<&SearchCursor>,
    ) -> Result<SearchPage, StoreError> {
        let start = cursor.copied().map_or(Start::Offset(0), Start::After);
        self.search_from(query, None, limit, &start)
    }

    /// [`Self::search`] limited to what [`AgentPolicy`] lets an agent see. Hidden clips are left
    /// out before the page is counted off, so a page is never short because of them.
    pub fn search_for_agent(
        &self,
        query: &ParsedQuery,
        policy: &AgentPolicy,
        limit: usize,
        offset: usize,
    ) -> Result<SearchPage, StoreError> {
        self.search_from(query, Some(policy), limit, &Start::Offset(offset))
    }

    /// Keyset-paginated [`Self::search_for_agent`] starting strictly after `cursor` (or from the
    /// top when `None`).
    pub fn search_for_agent_after(
        &self,
        query: &ParsedQuery,
        policy: &AgentPolicy,
        limit: usize,
        cursor: Option<SearchCursor>,
    ) -> Result<SearchPage, StoreError> {
        let start = cursor.map_or(Start::Offset(0), Start::After);
        self.search_from(query, Some(policy), limit, &start)
    }

    /// Current SQLite `PRAGMA data_version`, which increments whenever another connection commits.
    pub fn data_version(&self) -> Result<i64, StoreError> {
        Ok(self
            .conn
            .query_row("PRAGMA data_version", [], |r| r.get(0))?)
    }

    /// Highest monotonic `seq` currently stored in local `clip_events` (`0` when empty).
    pub fn latest_event_seq(&self) -> Result<i64, StoreError> {
        Ok(self
            .conn
            .query_row("SELECT coalesce(max(seq), 0) FROM clip_events", [], |r| {
                r.get(0)
            })?)
    }

    /// Appends a local-only lifecycle event to `clip_events` and returns its committed `seq`.
    pub fn record_event_with_seq(
        &self,
        event: &shelf_protocol::ClipEvent,
    ) -> Result<i64, StoreError> {
        let id_str = event.item_id.map(|id| id.to_string());
        self.conn
            .prepare_cached(
                "INSERT INTO clip_events (at_ms, item_id, kind, app_bundle_id, app_name, detail)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?
            .execute(params![
                to_i64(event.at_ms),
                id_str,
                event.kind.as_str(),
                event.app_bundle_id,
                event.app_name,
                event.detail
            ])?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Reads up to `limit` local-only lifecycle events with `seq > after_seq` in ascending order.
    pub fn events_after_seq(
        &self,
        after_seq: i64,
        limit: usize,
    ) -> Result<Vec<(i64, shelf_protocol::ClipEvent)>, StoreError> {
        use std::str::FromStr;
        let mut stmt = self.conn.prepare_cached(
            "SELECT seq, at_ms, item_id, kind, app_bundle_id, app_name, detail
             FROM clip_events
             WHERE seq > ?1
             ORDER BY seq ASC
             LIMIT ?2",
        )?;
        let cap = i64::try_from(limit).unwrap_or(50);
        let rows = stmt.query_map(params![after_seq, cap], |r| {
            let seq: i64 = r.get(0)?;
            let at_ms = u64::try_from(r.get::<_, i64>(1)?).unwrap_or(0);
            let item_str: Option<String> = r.get(2)?;
            let item_id = item_str
                .as_deref()
                .and_then(|s| shelf_protocol::ItemId::from_str(s).ok());
            let kind_str: String = r.get(3)?;
            let kind = match kind_str.as_str() {
                "copied" => Some(shelf_protocol::ClipEventKind::Copied),
                "copied_again" => Some(shelf_protocol::ClipEventKind::CopiedAgain),
                "pasted" => Some(shelf_protocol::ClipEventKind::Pasted),
                "copied_out" => Some(shelf_protocol::ClipEventKind::CopiedOut),
                "agent_read" => Some(shelf_protocol::ClipEventKind::AgentRead),
                "search_miss" => Some(shelf_protocol::ClipEventKind::SearchMiss),
                _ => None,
            };
            let app_bundle_id: Option<String> = r.get(4)?;
            let app_name: Option<String> = r.get(5)?;
            let detail: Option<String> = r.get(6)?;
            Ok(kind.map(|kind| {
                (
                    seq,
                    shelf_protocol::ClipEvent {
                        at_ms,
                        item_id,
                        kind,
                        app_bundle_id,
                        app_name,
                        detail,
                    },
                )
            }))
        })?;
        let mut out = Vec::new();
        for row in rows {
            if let Some(entry) = row? {
                out.push(entry);
            }
        }
        Ok(out)
    }

    /// Runs [`Self::search`] and says what it cost. For the work budgets in `shelf-climb`.
    pub fn search_work(
        &self,
        query: &ParsedQuery,
        limit: usize,
        offset: usize,
    ) -> Result<SearchWork, StoreError> {
        let Some(page) = self.build_page_query(query, None, limit, &Start::Offset(offset))? else {
            return Ok(SearchWork {
                rows: 0,
                steps: 0,
                sorts: 0,
            });
        };
        let mut stmt = self.conn.prepare(&page.sql)?;
        let rows = stmt
            .query_map(params_from_iter(page.values), row_to_clip_item)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(SearchWork {
            rows: rows.len(),
            steps: stmt.get_status(StatementStatus::VmStep),
            sorts: stmt.get_status(StatementStatus::Sort),
        })
    }

    /// Counts every clip, or every clip `policy` lets an agent see. Searches do not count, so ask
    /// for this only where the number is shown.
    pub fn count_items(&self, policy: Option<&AgentPolicy>) -> Result<u64, StoreError> {
        if policy.is_some_and(|p| !p.allow_read) {
            return Ok(0);
        }
        let mut filter = Filter::default();
        filter.add_policy(policy);
        let count: i64 = self
            .conn
            .prepare_cached(&format!(
                "SELECT count(*) FROM items i INDEXED BY idx_items_recency
                 WHERE i.deleted_at_ms IS NULL{}",
                filter.sql
            ))?
            .query_row(params_from_iter(filter.values), |r| r.get(0))?;
        Ok(u64::try_from(count).unwrap_or(0))
    }

    /// Returns the most recently used item matching optional `kind`, limited to what `policy`
    /// allows when one is given.
    pub fn latest_item(
        &self,
        kind: Option<ContentKind>,
        policy: Option<&AgentPolicy>,
    ) -> Result<Option<ClipItem>, StoreError> {
        let query = ParsedQuery {
            kind,
            ..Default::default()
        };
        let page = self.search_from(&query, policy, 1, &Start::Offset(0))?;
        Ok(page.items.into_iter().next())
    }

    fn search_from(
        &self,
        query: &ParsedQuery,
        policy: Option<&AgentPolicy>,
        limit: usize,
        start: &Start,
    ) -> Result<SearchPage, StoreError> {
        if limit == 0 || query.is_unsearchable() || policy.is_some_and(|p| !p.allow_read) {
            return Ok(SearchPage {
                items: Vec::new(),
                next: None,
            });
        }
        if !query.away_only {
            let Some(page) = self.build_page_query(query, policy, limit, start)? else {
                return Ok(SearchPage {
                    items: Vec::new(),
                    next: None,
                });
            };
            let mut stmt = self.conn.prepare_cached(&page.sql)?;
            let mut rows = stmt
                .query_map(params_from_iter(page.values), |r| {
                    Ok((row_to_clip_item(r)?, r.get("recency")?))
                })?
                .collect::<Result<Vec<(ClipItem, i64)>, _>>()?;

            let more = rows.len() > limit;
            rows.truncate(limit);
            let next = rows.last().filter(|_| more).map(|(_, r)| SearchCursor(*r));
            return Ok(SearchPage {
                items: rows.into_iter().map(|(item, _)| item).collect(),
                next,
            });
        }
        // `away_only` checks true blob/file presence so lost local blobs and unfetched remote
        // parts are both surfaced accurately while preserving cursor pagination.
        let (mut to_skip, mut cursor) = match start {
            Start::Offset(n) => (*n, None),
            Start::After(c) => (0, Some(*c)),
        };
        let mut items = Vec::with_capacity(limit);
        let mut last_recency: Option<i64> = None;
        let mut has_more = false;
        let chunk = limit.saturating_mul(2).clamp(64, 512);
        'outer: loop {
            let batch_start = cursor.map_or(Start::Offset(0), Start::After);
            let Some(page) = self.build_page_query(query, policy, chunk, &batch_start)? else {
                break;
            };
            let mut stmt = self.conn.prepare_cached(&page.sql)?;
            let mut rows = stmt
                .query_map(params_from_iter(page.values), |r| {
                    Ok((row_to_clip_item(r)?, r.get::<_, i64>("recency")?))
                })?
                .collect::<Result<Vec<(ClipItem, i64)>, _>>()?;
            let batch_more = rows.len() > chunk;
            rows.truncate(chunk);
            let Some(&(_, tail_recency)) = rows.last() else {
                break;
            };
            for (item, recency) in rows {
                if !matches!(self.item_presence(&item), ItemPresence::Remote { .. }) {
                    continue;
                }
                if to_skip > 0 {
                    to_skip -= 1;
                    continue;
                }
                if items.len() == limit {
                    has_more = true;
                    break 'outer;
                }
                items.push(item);
                last_recency = Some(recency);
            }
            if !batch_more {
                break;
            }
            cursor = Some(SearchCursor(tail_recency));
        }
        let next = last_recency.filter(|_| has_more).map(SearchCursor);
        Ok(SearchPage { items, next })
    }

    fn resolve_app_bundles(&self, app: &str) -> Result<Vec<String>, StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT bundle_id FROM apps
             WHERE instr(lower(name) || char(10) || lower(bundle_id), ?1) > 0",
        )?;
        let rows = stmt
            .query_map(params![app], |r| r.get(0))?
            .collect::<Result<Vec<String>, _>>()?;
        Ok(rows)
    }

    fn saved_count_at_most(&self, max: usize) -> Result<bool, StoreError> {
        let exceeds: bool = self
            .conn
            .prepare_cached(
                "SELECT EXISTS(
                     SELECT 1 FROM items INDEXED BY idx_items_saved_recency
                     WHERE deleted_at_ms IS NULL AND is_saved = 1
                     LIMIT 1 OFFSET ?1
                 )",
            )?
            .query_row(params![i64::try_from(max).unwrap_or(i64::MAX)], |r| {
                r.get(0)
            })?;
        Ok(!exceeds)
    }

    fn build_page_query(
        &self,
        query: &ParsedQuery,
        policy: Option<&AgentPolicy>,
        limit: usize,
        start: &Start,
    ) -> Result<Option<Filter>, StoreError> {
        let app_bundles = match &query.app {
            Some(app) => {
                let bundles = self.resolve_app_bundles(app)?;
                if bundles.is_empty() {
                    return Ok(None);
                }
                Some(bundles)
            }
            None => None,
        };
        let fts_match = query.to_fts5_match();
        let use_saved_exists = query.saved_only
            && fts_match.is_some()
            && self.saved_count_at_most(SAVED_EXISTS_MAX)?;
        Ok(Some(page_query(
            query,
            policy,
            limit,
            start,
            fts_match,
            app_bundles.as_deref(),
            use_saved_exists,
        )))
    }
}

fn choose_index(
    query: &ParsedQuery,
    app_bundles: Option<&[String]>,
    use_saved_exists: bool,
) -> &'static str {
    if use_saved_exists || query.saved_only {
        "idx_items_saved_recency"
    } else if query.lang.is_some() {
        "idx_items_lang_recency"
    } else if app_bundles.is_some_and(|bundles| bundles.len() == 1) {
        "idx_items_app_recency"
    } else if query.kind.is_some_and(|kind| kind != ContentKind::Text) {
        "idx_items_kind_recency"
    } else {
        "idx_items_recency"
    }
}

/// Builds the statement for one page plus one row, which says whether another page follows.
fn page_query(
    query: &ParsedQuery,
    policy: Option<&AgentPolicy>,
    limit: usize,
    start: &Start,
    fts_match: Option<String>,
    app_bundles: Option<&[String]>,
    use_saved_exists: bool,
) -> Filter {
    let mut filter = Filter::default();
    let index = choose_index(query, app_bundles, use_saved_exists);
    // Either source yields rows in `recency` order, so SQLite stops as soon as the page is
    // full. Projecting `{order} AS recency` lets SQLite prove the outer `ORDER BY` is already
    // satisfied and avoid a temporary B-tree sort. The page is picked from covering indexes alone.
    let (source, order) = if let Some(words) = fts_match {
        if use_saved_exists {
            filter.add(
                " AND EXISTS (SELECT 1 FROM items_fts WHERE items_fts MATCH ? AND rowid = i.recency)",
                SqlValue::Text(words),
            );
            (format!("items i INDEXED BY {index}"), "i.recency")
        } else {
            filter.add(" AND items_fts MATCH ?", SqlValue::Text(words));
            (
                format!(
                    "items_fts CROSS JOIN items i INDEXED BY {index}
                     ON i.recency = items_fts.rowid"
                ),
                "items_fts.rowid",
            )
        }
    } else {
        (format!("items i INDEXED BY {index}"), "i.recency")
    };
    if let Start::After(SearchCursor(recency)) = start {
        filter.add(&format!(" AND {order} < ?"), SqlValue::Integer(*recency));
    }
    if let Some(ms) = query.after_ms {
        filter.add(&format!(" AND {order} >= ?"), SqlValue::Integer(to_i64(ms)));
    }
    if let Some(ms) = query.before_ms {
        filter.add(&format!(" AND {order} < ?"), SqlValue::Integer(to_i64(ms)));
    }
    if let Some(ms) = query.recent_or_saved_after_ms {
        filter.add(
            &format!(" AND ({order} >= ? OR i.is_saved = 1)"),
            SqlValue::Integer(to_i64(ms)),
        );
    }
    if let Some(words) = query.excluded_fts5_match() {
        filter.add(
            " AND i.recency NOT IN (SELECT rowid FROM items_fts WHERE items_fts MATCH ?)",
            SqlValue::Text(words),
        );
    }
    if let Some(kind) = query.kind {
        if kind == ContentKind::Text {
            filter.add(" AND i.kind = ?", SqlValue::Text(kind.as_str().to_owned()));
        } else {
            filter.add(
                " AND i.kind = ? AND i.kind != 'text'",
                SqlValue::Text(kind.as_str().to_owned()),
            );
        }
    }
    if let Some(lang) = query.lang {
        filter.add(
            " AND i.lang = ? AND i.lang IS NOT NULL",
            SqlValue::Text(lang.as_str().to_owned()),
        );
    }
    if query.saved_only {
        filter.sql.push_str(" AND i.is_saved = 1");
    }
    if query.human_only {
        filter.sql.push_str(
            " AND (i.actor_kind IS NULL OR i.actor_kind != 'agent') \
              AND (i.source_bundle_id IS NULL OR i.source_bundle_id NOT LIKE 'agent.%')",
        );
    }
    if query.agent_only {
        filter
            .sql
            .push_str(" AND (i.actor_kind = 'agent' OR i.source_bundle_id LIKE 'agent.%')");
    }
    if query.has_page {
        filter.sql.push_str(" AND i.site IS NOT NULL");
    }
    if query.away_only {
        filter
            .sql
            .push_str(" AND (i.received = 1 OR i.representations_json != '[]')");
    }
    if !query.sources.is_empty() {
        let mut clauses = Vec::with_capacity(3);
        if query.sources.web {
            clauses.push("i.site IS NOT NULL");
        }
        if query.sources.agent {
            clauses.push("(i.actor_kind = 'agent' OR i.source_bundle_id LIKE 'agent.%')");
        }
        if query.sources.other_device {
            clauses.push("i.received != 0");
        }
        filter
            .sql
            .push_str(&format!(" AND ({})", clauses.join(" OR ")));
    }
    if let Some(device) = &query.device {
        filter.sql.push_str(
            " AND (instr(lower(i.origin_device), ?) > 0 \
                   OR i.origin_device IN (SELECT endpoint_id FROM sync_peers WHERE instr(lower(name), ?) > 0))",
        );
        filter.values.push(SqlValue::Text(device.clone()));
        filter.values.push(SqlValue::Text(device.clone()));
    }
    if let Some(bundles) = app_bundles {
        if bundles.len() == 1 {
            filter.add(
                " AND i.source_bundle_id = ? AND i.source_bundle_id IS NOT NULL",
                SqlValue::Text(bundles[0].clone()),
            );
        } else {
            let marks = vec!["?"; bundles.len()].join(", ");
            filter.sql.push_str(&format!(
                " AND i.source_bundle_id IN ({marks}) AND i.source_bundle_id IS NOT NULL"
            ));
            filter
                .values
                .extend(bundles.iter().cloned().map(SqlValue::Text));
        }
    }
    if let Some(site) = &query.site {
        filter.add(
            " AND instr('.' || i.site, ?) > 0",
            SqlValue::Text(format!(".{site}")),
        );
    }
    filter.add_policy(policy);

    let wanted = i64::try_from(limit)
        .unwrap_or(i64::MAX - 1)
        .saturating_add(1);
    filter.values.push(SqlValue::Integer(wanted));
    let offset = match start {
        Start::Offset(n) => i64::try_from(*n).unwrap_or(i64::MAX),
        Start::After(_) => 0,
    };
    filter.values.push(SqlValue::Integer(offset));

    filter.sql = format!(
        "SELECT {ITEM_COLUMNS}, i.recency
             FROM (
                 SELECT {order} AS recency FROM {source}
                 WHERE i.deleted_at_ms IS NULL{}
                 ORDER BY {order} DESC LIMIT ? OFFSET ?
             ) page
             CROSS JOIN items i ON i.recency = page.recency
             LEFT JOIN apps a ON a.bundle_id = i.source_bundle_id
             ORDER BY page.recency DESC",
        filter.sql
    );
    filter
}

/// SQL and its positional values, kept together so the two cannot drift apart.
#[derive(Default)]
struct Filter {
    sql: String,
    values: Vec<SqlValue>,
}

impl Filter {
    fn add(&mut self, clause: &str, value: SqlValue) {
        self.sql.push_str(clause);
        self.values.push(value);
    }

    fn add_policy(&mut self, policy: Option<&AgentPolicy>) {
        let Some(policy) = policy else {
            return;
        };
        self.sql.push_str(" AND i.is_local_only = 0");
        if !policy.blocked_bundles.is_empty() {
            let marks = vec!["?"; policy.blocked_bundles.len()].join(", ");
            self.sql.push_str(&format!(
                " AND (i.source_bundle_id IS NULL OR lower(i.source_bundle_id) NOT IN ({marks}))"
            ));
            self.values.extend(
                policy
                    .blocked_bundles
                    .iter()
                    .map(|b| SqlValue::Text(b.to_ascii_lowercase())),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DedupeMode, StoreConfig};
    use shelf_core::{FakeClock, classify_text, hash_bytes};
    use shelf_protocol::{DeviceId, ItemId};

    /// What the first page of `input` costs.
    fn work(store: &ShelfStore, input: &str) -> SearchWork {
        let work = store
            .search_work(&ParsedQuery::parse(input), 60, 0)
            .unwrap();
        assert_eq!(work.rows, 61, "{input:?}");
        work
    }

    #[test]
    fn a_page_costs_the_same_however_many_clips_match() {
        let dir = tempfile::tempdir().unwrap();
        let config = StoreConfig::new(dir.path().to_path_buf());
        let mut store = ShelfStore::open(&config, DeviceId::new("mac")).unwrap();
        let clock = FakeClock::new(1_766_586_000_000);
        let add = |store: &mut ShelfStore, ids: std::ops::Range<u64>| {
            let items: Vec<ClipItem> = ids
                .map(|i| {
                    let ms = clock.now_unix_ms() + i * 1_000;
                    let cls = classify_text(&format!("the thing to remember {i}"));
                    ClipItem {
                        id: ItemId::from_unix_ms(ms, [1; 10]),
                        created_at_ms: ms,
                        updated_at_ms: ms,
                        origin_device: DeviceId::new("mac"),
                        kind: cls.kind,
                        details: cls.details,
                        title: cls.title,
                        preview_text: cls.preview_text,
                        search_text: cls.search_text,
                        content_hash: hash_bytes(&i.to_be_bytes()),
                        source_app: None,
                        source_url: None,
                        representations: Vec::new(),
                        is_saved: false,
                        is_local_only: false,
                        deleted_at_ms: None,
                    }
                })
                .collect();
            store
                .insert_batch(&items, &[], DedupeMode::PreserveHistory, &clock, false)
                .unwrap();
        };
        let inputs = ["", "t", "th", "the", "the thing", "type:text"];
        add(&mut store, 0..200);
        let few = inputs.map(|input| work(&store, input));
        add(&mut store, 200..4_000);
        let many = inputs.map(|input| work(&store, input));
        assert_eq!(few, many);
    }

    #[test]
    fn filtered_searches_use_covering_indexes_without_temp_sorts() {
        use shelf_protocol::{
            CodeLanguage, CodeMeta, ColourMeta, FileEntry, FileMeta, ImageFormat, ImageMeta,
            ItemDetails, LinkMeta, SourceAppMeta,
        };

        let dir = tempfile::tempdir().unwrap();
        let config = StoreConfig::new(dir.path().to_path_buf());
        let mut store = ShelfStore::open(&config, DeviceId::new("mac")).unwrap();
        let clock = FakeClock::new(1_766_586_000_000);
        let app = |bundle_id: &str, name: &str| SourceAppMeta {
            bundle_id: bundle_id.to_owned(),
            name: name.to_owned(),
            accent_argb: None,
            icon_hash: None,
        };
        let apps = [
            app("com.example.browser", "Brave Browser"),
            app("com.example.chat", "Slack"),
            app("com.example.editor", "Zed"),
            app("com.example.files", "Finder"),
            app("com.example.design", "Figma"),
            app("com.example.shots", "Screenshot"),
        ];
        let items: Vec<ClipItem> = (0..4_000u64)
            .map(|i| {
                let ms = clock.now_unix_ms() + i * 1_000;
                let (kind, details, text, source_app, source_url) = match i % 1_000 {
                    0..=138 => (
                        ContentKind::Link,
                        ItemDetails::Link(LinkMeta {
                            url: format!("https://example.com/{i}"),
                            scheme: "https".to_owned(),
                            host: "example.com".to_owned(),
                            path_preview: format!("/{i}"),
                            title: None,
                        }),
                        format!("the link a note {i}"),
                        apps[0].clone(),
                        Some("https://example.com/page".to_owned()),
                    ),
                    139..=235 => (
                        ContentKind::Image,
                        ItemDetails::Image(ImageMeta {
                            width: 10,
                            height: 10,
                            format: ImageFormat::Png,
                            byte_size: 100,
                            thumb_hash: None,
                        }),
                        format!("the image a {i}"),
                        apps[5].clone(),
                        None,
                    ),
                    236..=281 => (
                        ContentKind::Code,
                        ItemDetails::Code(CodeMeta {
                            language: CodeLanguage::Rust,
                            line_count: 1,
                            char_count: 20,
                        }),
                        format!("fn error_{i}() {{}}"),
                        apps[2].clone(),
                        None,
                    ),
                    282..=289 => (
                        ContentKind::File,
                        ItemDetails::File(FileMeta {
                            entries: vec![FileEntry {
                                path: format!("/tmp/f{i}.pdf"),
                                file_name: format!("f{i}.pdf"),
                                extension: Some("pdf".to_owned()),
                                is_dir: false,
                                byte_size: Some(12),
                                modified_at_ms: None,
                            }],
                            thumb_hash: None,
                        }),
                        format!("a file {i}"),
                        apps[3].clone(),
                        None,
                    ),
                    290..=292 => (
                        ContentKind::Colour,
                        ItemDetails::Colour(ColourMeta {
                            r: 255,
                            g: 0,
                            b: 170,
                            a: 255,
                            original: "#FF00AA".to_owned(),
                        }),
                        "#FF00AA".to_owned(),
                        apps[4].clone(),
                        None,
                    ),
                    _ => {
                        let cls = classify_text(&format!("the a ordinary text note {i}"));
                        (
                            cls.kind,
                            cls.details,
                            cls.search_text,
                            apps[1].clone(),
                            None,
                        )
                    }
                };
                ClipItem {
                    id: ItemId::from_unix_ms(ms, [2; 10]),
                    created_at_ms: ms,
                    updated_at_ms: ms,
                    origin_device: DeviceId::new("mac"),
                    kind,
                    details,
                    title: Some(text.clone()),
                    preview_text: text.clone(),
                    search_text: text,
                    content_hash: hash_bytes(&i.to_be_bytes()),
                    source_app: Some(source_app),
                    source_url,
                    representations: Vec::new(),
                    is_saved: i % 250 == 0,
                    is_local_only: false,
                    deleted_at_ms: None,
                }
            })
            .collect();
        store
            .insert_batch(&items, &[], DedupeMode::PreserveHistory, &clock, false)
            .unwrap();

        let all_newest_first: Vec<ItemId> = items.iter().rev().map(|item| item.id).collect();
        let by_id: std::collections::HashMap<ItemId, &ClipItem> =
            items.iter().map(|item| (item.id, item)).collect();

        for (input, predicate) in [
            (
                "type:colour",
                (|item: &ClipItem| item.kind == ContentKind::Colour) as fn(&ClipItem) -> bool,
            ),
            ("type:file", |item| item.kind == ContentKind::File),
            ("type:code", |item| item.kind == ContentKind::Code),
            ("type:link", |item| item.kind == ContentKind::Link),
            ("type:image", |item| item.kind == ContentKind::Image),
            ("is:saved", |item| item.is_saved),
            ("app:figma", |item| {
                item.source_app
                    .as_ref()
                    .is_some_and(|a| a.bundle_id == "com.example.design")
            }),
            ("app:slack", |item| {
                item.source_app
                    .as_ref()
                    .is_some_and(|a| a.bundle_id == "com.example.chat")
            }),
            ("lang:rust", |item| {
                matches!(
                    &item.details,
                    ItemDetails::Code(meta) if meta.language == CodeLanguage::Rust
                )
            }),
        ] {
            let query = ParsedQuery::parse(input);
            let cost = store.search_work(&query, 60, 0).unwrap();
            assert_eq!(cost.sorts, 0, "{input:?}: unexpected sort");
            assert!(
                cost.steps < 4_000,
                "{input:?}: expected < 4000 steps, got {}",
                cost.steps
            );
            let page = store.search(&query, 60, 0).unwrap();
            let got: Vec<ItemId> = page.items.iter().map(|item| item.id).collect();
            let expected: Vec<ItemId> = all_newest_first
                .iter()
                .copied()
                .filter(|id| predicate(by_id[id]))
                .take(60)
                .collect();
            assert_eq!(got, expected, "{input:?}: result mismatch");
        }

        // Unknown app returns immediately with zero steps and no rows.
        let missing = ParsedQuery::parse("app:doesnotexist");
        let missing_cost = store.search_work(&missing, 60, 0).unwrap();
        assert_eq!(
            missing_cost,
            SearchWork {
                rows: 0,
                steps: 0,
                sorts: 0
            }
        );
        assert!(store.search(&missing, 60, 0).unwrap().items.is_empty());

        // Common word + rare saved filter avoids scanning all FTS postings and sorts.
        let saved_word = ParsedQuery::parse("a is:saved");
        let saved_word_cost = store.search_work(&saved_word, 60, 0).unwrap();
        assert_eq!(saved_word_cost.sorts, 0);
        assert!(
            saved_word_cost.steps < 4_000,
            "a is:saved: expected < 4000 steps, got {}",
            saved_word_cost.steps
        );

        // Plain common word and mixed FTS + filter queries also avoid temporary sorts.
        for input in ["the", "the type:link", "error app:zed"] {
            let cost = store
                .search_work(&ParsedQuery::parse(input), 60, 0)
                .unwrap();
            assert_eq!(cost.sorts, 0, "{input:?}: unexpected sort");
        }
    }

    #[test]
    fn search_cursor_encodes_url_safe_and_paginates_across_concurrent_inserts() {
        for raw in [0i64, 1, -1, 1_766_586_000_000, i64::MAX, i64::MIN] {
            let cursor = SearchCursor(raw);
            let encoded = cursor.encode();
            assert!(
                encoded
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_'),
                "{encoded}"
            );
            assert_eq!(SearchCursor::decode(&encoded), Some(cursor));
        }
        assert_eq!(SearchCursor::decode(""), None);
        assert_eq!(SearchCursor::decode("c1_short"), None);
        assert_eq!(SearchCursor::decode("v2_0000000000000000"), None);
        assert_eq!(SearchCursor::decode("c1_zzzzzzzzzzzzzzzz"), None);

        let dir = tempfile::tempdir().unwrap();
        let config = StoreConfig::new(dir.path().to_path_buf());
        let mut store = ShelfStore::open(&config, DeviceId::new("mac")).unwrap();
        let clock = FakeClock::new(1_766_586_000_000);
        let insert_one = |store: &mut ShelfStore, i: u64, salt: u8| {
            let ms = clock.now_unix_ms() + i * 1_000;
            let cls = classify_text(&format!("cursor clip {i}"));
            let item = ClipItem {
                id: ItemId::from_unix_ms(ms, [salt; 10]),
                created_at_ms: ms,
                updated_at_ms: ms,
                origin_device: DeviceId::new("mac"),
                kind: cls.kind,
                details: cls.details,
                title: cls.title,
                preview_text: cls.preview_text,
                search_text: cls.search_text,
                content_hash: hash_bytes(&format!("{salt}-{i}").into_bytes()),
                source_app: None,
                source_url: None,
                representations: Vec::new(),
                is_saved: false,
                is_local_only: false,
                deleted_at_ms: None,
            };
            store
                .insert_batch(&[item], &[], DedupeMode::PreserveHistory, &clock, false)
                .unwrap();
        };

        for i in 0..5u64 {
            insert_one(&mut store, i, 1);
        }
        let query = ParsedQuery::default();
        let page1 = store.search_page_after_cursor(&query, 2, None).unwrap();
        assert_eq!(page1.items.len(), 2);
        let token = page1.next.unwrap().encode();
        let page1_ids: Vec<ItemId> = page1.items.iter().map(|i| i.id).collect();

        // Concurrent insert newer than page 1 must not shift page 2.
        insert_one(&mut store, 100, 2);

        let decoded = SearchCursor::decode(&token).unwrap();
        let page2 = store
            .search_page_after_cursor(&query, 2, Some(&decoded))
            .unwrap();
        assert_eq!(page2.items.len(), 2);
        let page2_ids: Vec<ItemId> = page2.items.iter().map(|i| i.id).collect();
        for id in &page2_ids {
            assert!(!page1_ids.contains(id), "duplicate across pages: {id}");
        }
        let page3 = store
            .search_page_after_cursor(&query, 2, page2.next.as_ref())
            .unwrap();
        assert_eq!(page3.items.len(), 1);
        assert!(page3.next.is_none());
    }

    #[test]
    fn event_cursor_helpers_track_monotonic_sequences() {
        use shelf_protocol::{ClipEvent, ClipEventKind};

        let dir = tempfile::tempdir().unwrap();
        let config = StoreConfig::new(dir.path().to_path_buf());
        let store = ShelfStore::open(&config, DeviceId::new("mac")).unwrap();
        assert_eq!(store.latest_event_seq().unwrap(), 0);
        assert!(store.data_version().is_ok());

        let seq1 = store
            .record_event_with_seq(&ClipEvent {
                at_ms: 1_000,
                item_id: None,
                kind: ClipEventKind::CopiedAgain,
                app_bundle_id: None,
                app_name: Some("popclip".to_owned()),
                detail: Some("trigger:popclip".to_owned()),
            })
            .unwrap();
        let seq2 = store
            .record_event_with_seq(&ClipEvent {
                at_ms: 2_000,
                item_id: None,
                kind: ClipEventKind::Copied,
                app_bundle_id: None,
                app_name: Some("codex".to_owned()),
                detail: Some("put".to_owned()),
            })
            .unwrap();
        assert!(seq2 > seq1);
        assert_eq!(store.latest_event_seq().unwrap(), seq2);
        let after1 = store.events_after_seq(seq1, 10).unwrap();
        assert_eq!(after1.len(), 1);
        assert_eq!(after1[0].0, seq2);
        assert_eq!(after1[0].1.kind, ClipEventKind::Copied);
    }
}
