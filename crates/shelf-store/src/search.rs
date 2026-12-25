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

    /// Runs [`Self::search`] and says what it cost. For the work budgets in `shelf-climb`.
    pub fn search_work(
        &self,
        query: &ParsedQuery,
        limit: usize,
        offset: usize,
    ) -> Result<SearchWork, StoreError> {
        let page = page_query(query, None, limit, &Start::Offset(offset));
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
            let page = page_query(query, policy, limit, start);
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
            let page = page_query(query, policy, chunk, &batch_start);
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
}

/// Builds the statement for one page plus one row, which says whether another page follows.
fn page_query(
    query: &ParsedQuery,
    policy: Option<&AgentPolicy>,
    limit: usize,
    start: &Start,
) -> Filter {
    let mut filter = Filter::default();
    // Either source yields rows in `recency` order, so SQLite stops as soon as the page is
    // full. The page is picked from the index alone. Only its rows are then read in full.
    let (source, order) = if let Some(words) = query.to_fts5_match() {
        filter.add(" AND items_fts MATCH ?", SqlValue::Text(words));
        (
            "items_fts CROSS JOIN items i INDEXED BY idx_items_recency
                     ON i.recency = items_fts.rowid",
            "items_fts.rowid",
        )
    } else {
        ("items i INDEXED BY idx_items_recency", "i.recency")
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
    if let Some(words) = query.excluded_fts5_match() {
        filter.add(
            " AND i.recency NOT IN (SELECT rowid FROM items_fts WHERE items_fts MATCH ?)",
            SqlValue::Text(words),
        );
    }
    if let Some(kind) = query.kind {
        filter.add(" AND i.kind = ?", SqlValue::Text(kind.as_str().to_owned()));
    }
    if let Some(lang) = query.lang {
        filter.add(" AND i.lang = ?", SqlValue::Text(lang.as_str().to_owned()));
    }
    if query.saved_only {
        filter.sql.push_str(" AND i.is_saved = 1");
    }
    if query.agent_only {
        filter
            .sql
            .push_str(" AND i.source_bundle_id LIKE 'agent.%'");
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
            clauses.push("i.source_bundle_id LIKE 'agent.%'");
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
    if let Some(app) = &query.app {
        filter.add(
            " AND i.source_bundle_id IN (
                      SELECT bundle_id FROM apps
                      WHERE instr(lower(name) || char(10) || lower(bundle_id), ?) > 0)",
            SqlValue::Text(app.clone()),
        );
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
                 SELECT i.recency AS recency FROM {source}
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
}
