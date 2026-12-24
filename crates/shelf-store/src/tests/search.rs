//! Search gives the same answer as reading every clip, in order of last use, to the very end.

use super::{capture, open, png, rep, text};
use crate::{IngestSourceApp, ShelfStore};
use shelf_core::{AgentPolicy, Clock, FakeClock, ParsedQuery};
use shelf_protocol::{ClipItem, ItemId};

const WORDS: &[&str] = &[
    "the", "they", "then", "a", "and", "of", "to", "café", "error", "build", "https", "rare",
];

/// Clips of common words from two apps, some starred, some pictures, some copied twice.
fn fill(store: &mut ShelfStore, clock: &FakeClock, n: usize) -> Vec<ItemId> {
    let app = |bundle: &str, name: &str| IngestSourceApp {
        bundle_id: bundle.into(),
        name: name.into(),
        accent_argb: None,
        icon_png: None,
    };
    let apps = [app("dev.zed.Zed", "Zed"), app("com.apple.Safari", "Safari")];
    let body = |i: usize| {
        let mut words = vec![format!("n{i}")];
        words.extend((0..6).map(|k| WORDS[(i * 31 + k * k * 7) % WORDS.len()].to_owned()));
        words.join(" ")
    };
    let mut ids = Vec::new();
    for i in 0..n {
        clock.advance(3_600_000);
        let formats = if i % 9 == 0 {
            vec![rep("public.png", png(i as u32))]
        } else {
            vec![text(&body(i))]
        };
        let item = capture(store, &[formats], Some(&apps[i % 2]), clock);
        if i % 11 == 0 {
            store.set_saved(item.id, true, clock).unwrap();
        }
        ids.push(item.id);
        if i % 13 == 12 && (i / 2) % 9 != 0 {
            clock.advance(60_000);
            capture(
                store,
                &[vec![text(&body(i / 2))]],
                Some(&apps[i % 2]),
                clock,
            );
        }
    }
    ids
}

fn words_of(item: &ClipItem) -> Vec<String> {
    let app = item.source_app.as_ref().map_or("", |a| a.name.as_str());
    format!(
        "{} {} {app}",
        item.title.as_deref().unwrap_or(""),
        item.search_text
    )
    .to_lowercase()
    .replace('é', "e")
    .split(|c: char| !c.is_alphanumeric())
    .map(str::to_owned)
    .collect()
}

fn scroll(store: &ShelfStore, query: &ParsedQuery, page: usize) -> Vec<ItemId> {
    let mut out = Vec::new();
    let mut result = store.search(query, page, 0).unwrap();
    loop {
        out.extend(result.items.iter().map(|item| item.id));
        let Some(next) = result.next else {
            return out;
        };
        assert_eq!(result.items.len(), page);
        result = store.search_after(query, page, next).unwrap();
    }
}

#[test]
fn every_search_matches_a_plain_scan_to_the_last_page() {
    let dir = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_586_000_000);
    let mut store = open(dir.path(), "mac");
    let ids = fill(&mut store, &clock, 400);
    store.hide_item(ids[200], &clock).unwrap();

    let mut all: Vec<ClipItem> = ids
        .iter()
        .map(|id| store.get_item(*id).unwrap().unwrap())
        .filter(|item| item.deleted_at_ms.is_none())
        .collect();
    all.sort_by_key(|item| std::cmp::Reverse(item.updated_at_ms));
    // The clips copied twice are the ones row order would put in the wrong place.
    assert!(!all.is_sorted_by_key(|item| std::cmp::Reverse(item.created_at_ms)));

    type Test<'a> = Box<dyn Fn(&ClipItem) -> bool + 'a>;
    let has = |item: &ClipItem, prefix: &str| words_of(item).iter().any(|w| w.starts_with(prefix));
    let from = |item: &ClipItem, name: &str| item.source_app.as_ref().unwrap().name == name;
    let middle = all[150].updated_at_ms;
    let cases: Vec<(&str, Test<'_>)> = vec![
        ("", Box::new(|_| true)),
        ("t", Box::new(|i| has(i, "t"))),
        ("th", Box::new(|i| has(i, "th"))),
        ("the", Box::new(|i| has(i, "the"))),
        ("th err", Box::new(|i| has(i, "th") && has(i, "err"))),
        ("CAFE", Box::new(|i| has(i, "cafe"))),
        ("cafe\u{301}", Box::new(|i| has(i, "cafe"))),
        ("n3", Box::new(|i| has(i, "n3"))),
        (
            "the -error",
            Box::new(|i| has(i, "the") && !words_of(i).contains(&"error".into())),
        ),
        (
            "-error",
            Box::new(|i| !words_of(i).contains(&"error".into())),
        ),
        ("type:image", Box::new(|i| i.kind.as_str() == "image")),
        ("is:saved", Box::new(|i| i.is_saved)),
        ("app:saf", Box::new(|i| from(i, "Safari"))),
        (
            "the app:zed is:saved",
            Box::new(|i| has(i, "the") && from(i, "Zed") && i.is_saved),
        ),
        ("absentword", Box::new(|_| false)),
        ("++", Box::new(|_| false)),
    ];
    for (input, test) in &cases {
        let expected: Vec<ItemId> = all.iter().filter(|i| test(i)).map(|i| i.id).collect();
        let query = ParsedQuery::parse(input);
        assert_eq!(scroll(&store, &query, 17), expected, "scrolling {input:?}");
        let deep = store.search(&query, 25, 40).unwrap();
        let deep: Vec<ItemId> = deep.items.iter().map(|i| i.id).collect();
        let expected_deep: Vec<ItemId> = expected.iter().skip(40).take(25).copied().collect();
        assert_eq!(deep, expected_deep, "offset into {input:?}");

        let mut recent = query.clone();
        recent.after_ms = Some(middle);
        let mut older = query;
        older.before_ms = Some(middle);
        let split = [scroll(&store, &recent, 60), scroll(&store, &older, 60)].concat();
        assert_eq!(split, expected, "both sides of a date for {input:?}");
    }
    assert_eq!(store.count_items(None).unwrap() as usize, all.len());
}

#[test]
fn use_decides_the_order_and_starring_is_not_use() {
    let dir = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_586_000_000);
    let mut store = open(dir.path(), "mac");
    let copy = |store: &mut ShelfStore, body: &str| {
        clock.advance(1_000);
        capture(store, &[vec![text(body)]], None, &clock).id
    };
    let first = copy(&mut store, "common first");
    let second = copy(&mut store, "common second");
    let third = copy(&mut store, "common third");
    assert_eq!(copy(&mut store, "common first"), first);
    store.set_saved(second, true, &clock).unwrap();
    for input in ["", "common"] {
        let order = scroll(&store, &ParsedQuery::parse(input), 2);
        assert_eq!(order, [first, third, second], "{input:?}");
    }
    assert_eq!(store.latest_item(None, None).unwrap().unwrap().id, first);
}

#[test]
fn scrolling_neither_repeats_nor_misses_when_a_clip_arrives() {
    let dir = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_586_000_000);
    let mut store = open(dir.path(), "mac");
    fill(&mut store, &clock, 30);
    let query = ParsedQuery::default();
    let before = scroll(&store, &query, 100);
    let page = store.search(&query, 10, 0).unwrap();
    clock.advance(1_000);
    capture(&mut store, &[vec![text("just arrived")]], None, &clock);
    let rest = store.search_after(&query, 100, page.next.unwrap()).unwrap();
    assert_eq!(rest.next, None);
    let seen: Vec<ItemId> = page.items.iter().chain(&rest.items).map(|i| i.id).collect();
    assert_eq!(seen, before);
}

#[test]
fn agents_get_full_pages_and_counts_of_only_what_they_may_see() {
    let dir = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_586_000_000);
    let mut store = open(dir.path(), "mac");
    fill(&mut store, &clock, 100);
    let policy = AgentPolicy {
        blocked_bundles: ["COM.apple.safari".to_owned()].into(),
        ..Default::default()
    };
    let page = store
        .search_for_agent(&ParsedQuery::default(), &policy, 40, 0)
        .unwrap();
    assert_eq!(page.items.len(), 40);
    let visible = |i: &ClipItem| i.source_app.as_ref().unwrap().name == "Zed";
    assert!(page.items.iter().all(visible));
    assert_eq!(store.count_items(Some(&policy)).unwrap(), 50);
    assert!(clock.now_unix_ms() > 0);
}

#[test]
fn typed_dates_use_this_machines_time_zone() {
    let dir = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_586_000_000);
    let store = open(dir.path(), "mac");
    let query = store.parse_query("after:today notes", &clock).unwrap();
    let start = query.after_ms.unwrap();
    assert!((0..25 * 3_600_000).contains(&(clock.now_unix_ms() - start)));
    // Zones differ by whole quarter hours.
    assert_eq!(start % 900_000, 0);
    assert_eq!(query.terms.len(), 1);
}
