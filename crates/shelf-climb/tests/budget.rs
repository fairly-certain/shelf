//! How much work Shelf does, held to `perf/budget.json`. Work does not vary with a busy machine, so
//! `make check` can fail on it where it could not fail on time.
//!
//! A change that does more work has to raise the budget in the same commit, where a reader sees it.
//! After doing less, lower it: `make climb-budget` writes what the code does now.

#![cfg(test)]

use std::alloc::System;
use std::collections::BTreeMap;
use std::path::Path;

use shelf_climb::build::{DEVICE, build, open};
use shelf_climb::dice::Dice;
use shelf_climb::history::{Maker, NOW_MS, TUNING_SEED, picture, plain};
use shelf_climb::queries::{PAGE, cases};
use shelf_core::{FakeClock, ParsedQuery, PrivacyPolicy};
use shelf_protocol::DeviceId;
use shelf_store::durable::{flushes, write_atomic};
use shelf_store::{
    IngestOptions, RawRepresentation, SearchOptions, ShelfStore, ingest_clipboard_items,
};
use stats_alloc::{INSTRUMENTED_SYSTEM, Region, StatsAlloc};

#[global_allocator]
static ALLOCATOR: &StatsAlloc<System> = &INSTRUMENTED_SYSTEM;

/// Enough clips that reading them all would show.
const CLIPS: usize = 4_000;

type Work = BTreeMap<String, u64>;

fn kib(bytes: usize) -> u64 {
    bytes.div_ceil(1024) as u64
}

fn measure_searches(store: &ShelfStore, work: &mut Work) {
    let words = Maker::new(TUNING_SEED);
    for case in cases(words.words(), CLIPS) {
        let cost = store.search_work(&case.query, PAGE, case.offset).unwrap();
        // The dearest query in each group speaks for it.
        for (what, n) in [("steps", cost.steps), ("sorts", cost.sorts)] {
            let worst = work
                .entry(format!("search, {}: {what}", case.group))
                .or_default();
            *worst = (*worst).max(u64::try_from(n).unwrap());
        }
        let region = Region::new(ALLOCATOR);
        store.search(&case.query, PAGE, case.offset).unwrap();
        let bytes = kib(region.change().bytes_allocated);
        let worst = work
            .entry(format!("search, {}: KiB allocated", case.group))
            .or_default();
        *worst = (*worst).max(bytes);
    }
}

fn measure_captures(store: &mut ShelfStore, work: &mut Work) {
    let clock = FakeClock::new(NOW_MS + 1_000);
    let mut dice = Dice::new(1);
    let text = "a sentence somebody copied out of a page ".repeat(12);
    let format = |uti: &str, bytes: Vec<u8>| RawRepresentation {
        uti: uti.to_owned(),
        bytes,
    };
    let page = |text: &str| {
        vec![
            plain(text),
            format("public.html", format!("<p>{text}</p>").into_bytes()),
            format("org.chromium.source-url", b"https://example.com/a".to_vec()),
        ]
    };
    let shot = picture(&mut dice, 3_456, 2_234);
    let captures = [
        ("text", vec![plain(&text)]),
        ("text again", vec![plain(&text)]),
        ("web page", page(&format!("another {text}"))),
        ("screenshot", vec![format("public.png", shot)]),
    ];
    for (name, formats) in captures {
        clock.advance(1_000);
        let items = [formats];
        let flushed = flushes();
        let region = Region::new(ALLOCATOR);
        ingest_clipboard_items(
            store,
            &items,
            None,
            &PrivacyPolicy::default(),
            &DeviceId::new(DEVICE),
            &clock,
            &IngestOptions::default(),
        )
        .unwrap();
        let bytes = kib(region.change().bytes_allocated);
        work.insert(format!("capture, {name}: KiB allocated"), bytes);
        work.insert(
            format!("capture, {name}: disk flushes"),
            flushes() - flushed,
        );
    }
}

/// How often copying stops to fold the write-ahead log into the database, which takes tens of
/// milliseconds. The log's header counts it.
fn measure_folds(dir: &Path, store: &mut ShelfStore, work: &mut Work) {
    let folded = || {
        let log = std::fs::read(dir.join("history.sqlite-wal")).unwrap();
        u32::from_be_bytes(log[12..16].try_into().unwrap())
    };
    store.trim_memory().unwrap();
    let mut copy = |n: usize| {
        let text = format!("{n} {}", "a sentence somebody copied ".repeat(20));
        let device = DeviceId::new(DEVICE);
        ingest_clipboard_items(
            store,
            &[vec![plain(&text)]],
            None,
            &PrivacyPolicy::default(),
            &device,
            &FakeClock::new(NOW_MS + 10_000 + n as u64),
            &IngestOptions::default(),
        )
        .unwrap();
    };
    copy(0);
    let before = folded();
    (1..300).for_each(copy);
    work.insert(
        "capture, 300 copies without rest: times the log is folded".to_owned(),
        u64::from(folded() - before),
    );
}

/// Memory footprint and allocation budgets for the tiered in-memory search index.
fn measure_mem_index(store: &ShelfStore, work: &mut Work) {
    let index = store.build_mem_index().unwrap();
    work.insert(
        "mem_index, 4k clips: KiB heap".to_owned(),
        kib(index.estimated_heap_bytes()),
    );
    let q1 = ParsedQuery::parse("th");
    let q2 = ParsedQuery::parse("the");
    let lean = SearchOptions {
        include_facets: true,
        include_day_histogram: false,
    };
    let cold_region = Region::new(ALLOCATOR);
    let r1 = index.search_with_options(&q1, None, PAGE, 0, lean);
    std::hint::black_box(&r1);
    work.insert(
        "mem_index, search cold: KiB allocated".to_owned(),
        kib(cold_region.change().bytes_allocated),
    );
    let inc_region = Region::new(ALLOCATOR);
    let r2 = index.search_with_options(&q2, None, PAGE, 0, lean);
    std::hint::black_box(&r2);
    work.insert(
        "mem_index, search incremental: KiB allocated".to_owned(),
        kib(inc_region.change().bytes_allocated),
    );
}

#[test]
fn work_stays_within_budget() {
    let dir = tempfile::tempdir().unwrap();
    let clips = Maker::new(TUNING_SEED).history(CLIPS);
    build(dir.path(), &clips).unwrap();
    let mut store = open(dir.path()).unwrap();
    let mut work = Work::new();
    // Statements are prepared once per connection. Do that before counting.
    measure_searches(&store, &mut Work::new());
    measure_searches(&store, &mut work);
    measure_mem_index(&store, &mut work);
    measure_captures(&mut store, &mut work);
    measure_folds(dir.path(), &mut store, &mut work);

    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../perf/budget.json");
    let system = std::env::consts::OS;
    let saved = std::fs::read_to_string(&file).unwrap_or_else(|_| "{}".to_owned());
    let mut budgets: BTreeMap<String, Work> = serde_json::from_str(&saved).unwrap();
    if std::env::var_os("SHELF_WRITE_BUDGET").is_some() {
        budgets.insert(system.to_owned(), work);
        let text = serde_json::to_string_pretty(&budgets).unwrap() + "\n";
        write_atomic(&file, text.as_bytes()).unwrap();
        return;
    }
    let budget = budgets.get(system).cloned().unwrap_or_default();
    let mut over = Vec::new();
    let mut under = Vec::new();
    for (what, did) in &work {
        let allowed = budget.get(what).copied().unwrap_or(0);
        // Allocation sizes move a little with the length of the temporary folder's name.
        let slack = if what.ends_with("allocated") {
            allowed / 50 + 1
        } else {
            0
        };
        if *did > allowed + slack {
            over.push(format!("{what}: {did}, budget {allowed}"));
        } else if *did + slack < allowed {
            under.push(format!("{what}: {did}, budget {allowed}"));
        }
    }
    if !under.is_empty() {
        eprintln!(
            "less work than budgeted, so `make climb-budget`:\n{}",
            under.join("\n")
        );
    }
    assert!(
        over.is_empty(),
        "more work than budgeted:\n{}",
        over.join("\n")
    );
    assert_eq!(
        budget.len(),
        work.len(),
        "budget.json lists something not measured"
    );
}
