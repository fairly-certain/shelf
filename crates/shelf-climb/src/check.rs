//! The slow, obvious search: read every clip and keep the ones that match. Every timed answer is
//! compared with it, so a fast wrong answer fails.

use shelf_core::{ParsedQuery, QueryTerm};
use shelf_protocol::{ClipItem, ItemId};

/// Every clip, most recently used first, with its words ready to compare.
#[derive(Debug)]
pub struct Scan<'a> {
    clips: Vec<(&'a ClipItem, String)>,
}

impl<'a> Scan<'a> {
    pub fn new(items: &'a [ClipItem]) -> Self {
        let mut clips: Vec<_> = items.iter().map(|item| (item, words_of(item))).collect();
        clips.sort_by_key(|(item, _)| std::cmp::Reverse(item.updated_at_ms));
        Self { clips }
    }

    /// The clips `query` should find, skipping `offset` of them.
    pub fn find(&self, query: &ParsedQuery, offset: usize, limit: usize) -> Vec<ItemId> {
        let wanted: Vec<String> = query
            .terms
            .iter()
            .map(|term| match term {
                QueryTerm::Token(word) => format!(" {}", fold(word)),
                QueryTerm::Phrase(words) => format!(" {} ", fold(words)),
            })
            .collect();
        let unwanted: Vec<String> = query
            .excluded_terms
            .iter()
            .map(|word| format!(" {} ", fold(word)))
            .collect();
        self.clips
            .iter()
            .filter(|(item, words)| {
                query.kind.is_none_or(|kind| item.kind == kind)
                    && (!query.saved_only || item.is_saved)
                    && query.after_ms.is_none_or(|ms| item.updated_at_ms >= ms)
                    && query.before_ms.is_none_or(|ms| item.updated_at_ms < ms)
                    && query.app.as_ref().is_none_or(|app| {
                        item.source_app.as_ref().is_some_and(|source| {
                            source.name.to_lowercase().contains(app)
                                || source.bundle_id.to_lowercase().contains(app)
                        })
                    })
                    && wanted.iter().all(|w| words.contains(w.as_str()))
                    && !unwanted.iter().any(|w| words.contains(w.as_str()))
            })
            .skip(offset)
            .take(limit)
            .map(|(item, _)| item.id)
            .collect()
    }
}

/// Folded words with one space round each, and a bar between the fields so a phrase cannot span two.
fn words_of(item: &ClipItem) -> String {
    let app = item.source_app.as_ref().map_or("", |app| app.name.as_str());
    let fields = [item.title.as_deref().unwrap_or(""), &item.search_text, app];
    let mut out = String::with_capacity(item.search_text.len() + 64);
    for field in fields {
        for word in fold(field)
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
        {
            out.push(' ');
            out.push_str(word);
        }
        out.push_str(" |");
    }
    out
}

/// Lower case without accents, for the letters the made-up languages use. `ł` is a letter of its own.
fn fold(text: &str) -> String {
    text.chars()
        .flat_map(char::to_lowercase)
        .map(|c| match c {
            'á' | 'ą' => 'a',
            'é' | 'ę' => 'e',
            'í' => 'i',
            'ó' => 'o',
            'ú' => 'u',
            'ć' => 'c',
            'ń' => 'n',
            'ś' => 's',
            'ź' | 'ż' => 'z',
            other => other,
        })
        .collect()
}
