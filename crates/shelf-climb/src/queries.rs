//! What gets typed into the search box while timing it.

use shelf_core::{LocalTime, ParsedQuery};

use crate::history::NOW_MS;
use crate::words::Vocabulary;

/// Clips the app asks for at a time.
pub const PAGE: usize = 60;

/// One search.
#[derive(Debug, Clone)]
pub struct Case {
    pub group: &'static str,
    pub typed: String,
    pub query: ParsedQuery,
    pub offset: usize,
}

/// Every search timed, in the order they run.
pub fn cases(words: &Vocabulary, clips: usize) -> Vec<Case> {
    let mut out = Vec::new();
    let mut add = |group, typed: &str, offset| {
        out.push(Case {
            group,
            typed: typed.to_owned(),
            query: parse(typed),
            offset,
        });
    };
    add("no words", "", 0);
    for letter in 'a'..='z' {
        add("one letter", &letter.to_string(), 0);
    }
    // Every seventh of the 676 pairs reaches each first letter and each second letter.
    for n in (0..676usize).step_by(7) {
        let letter = |n: usize| char::from(b'a' + (n % 26) as u8);
        add(
            "two letters",
            &format!("{}{}", letter(n / 26), letter(n)),
            0,
        );
    }
    for rank in 0..20 {
        add("common word", words.at_rank(rank), 0);
    }
    for rank in (1_000..21_000).step_by(1_000) {
        add("rare word", words.at_rank(rank), 0);
    }
    for typed in [
        "the an",
        "in th re",
        "invoice pay",
        "\"in the\"",
        "the -and",
        "agus an",
        "zażółć",
        "مدرسة",
        "zzqxv",
    ] {
        add("several words", typed, 0);
    }
    for typed in [
        "type:image",
        "type:link",
        "type:code",
        "type:file",
        "type:colour",
        "is:saved",
        "app:slack",
        "app:figma",
        "the type:link",
        "a is:saved",
        "error app:zed",
    ] {
        add("filter", typed, 0);
    }
    for typed in [
        "after:monday",
        "before:2025-03-01",
        "after:2025-06-01 before:2025-06-08",
        "the before:2025-03-01",
        "a after:2025-10-01 before:2025-10-02",
    ] {
        add("date", typed, 0);
    }
    for (typed, tenths) in [("", 8), ("", 4), ("the", 2), ("a", 3), ("type:link", 1)] {
        add("deep page", typed, clips * tenths / 10);
    }
    out
}

/// Parses with "now" in the made-up history and in UTC, so every machine asks the same thing.
pub fn parse(typed: &str) -> ParsedQuery {
    ParsedQuery::parse_local(
        typed,
        &LocalTime {
            now_ms: NOW_MS,
            utc_offset_at: &|_| 0,
        },
    )
}
