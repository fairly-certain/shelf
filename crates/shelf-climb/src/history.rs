//! A made-up year of copying, in the shape of a real one.
//!
//! The shares, sizes and re-use follow counts taken from one person's history of 23,095 clips
//! (`fairly-certain-internal/research/shelf/04-usage-evidence.md`). Nothing here is, or is derived
//! from, anything anybody copied. Pictures are the exception to the shape: they are small, because a
//! real year of them is a gigabyte and none of the measurements read them.

use std::collections::HashSet;
use std::io::Cursor;

use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use shelf_store::{IngestSourceApp, RawRepresentation};

use crate::dice::Dice;
use crate::words::{Tongue, Vocabulary};

/// The history everything is tuned against.
pub const TUNING_SEED: u64 = 1;
/// The history nothing is tuned against. Only the last check before keeping a change reads it.
pub const HELD_OUT_SEED: u64 = 7_919;
/// Clips in either history.
pub const CLIPS: usize = 25_000;
/// "Now" in the made-up history.
pub const NOW_MS: u64 = 1_766_586_000_000;

const DAY_MS: u64 = 86_400_000;
const DAYS: u64 = 365;
/// Dictation arrived this many days ago.
const DICTATION_DAYS: u64 = 21;

/// Characters in a text that was not dictated.
const TEXT_LENGTH: &[(u64, u64)] = &[
    (20, 3),
    (100, 16),
    (250, 45),
    (500, 150),
    (750, 520),
    (900, 1_500),
    (960, 3_400),
    (990, 9_000),
    (999, 30_000),
    (1_000, 90_000),
];
const DICTATED_WORDS: &[(u64, u64)] = &[
    (50, 3),
    (250, 14),
    (500, 30),
    (750, 58),
    (950, 130),
    (1_000, 260),
];
/// How long until a clip that is needed again is needed again.
const REUSE_GAP_MS: &[(u64, u64)] = &[
    (170, 60_000),
    (490, 600_000),
    (640, 3_600_000),
    (730, DAY_MS),
    (850, 30 * DAY_MS),
    (1_000, 330 * DAY_MS),
];

struct App {
    bundle: &'static str,
    name: &'static str,
    /// Copies carry HTML and the page they came from.
    web: bool,
}

const fn app(bundle: &'static str, name: &'static str, web: bool) -> App {
    App { bundle, name, web }
}

const APPS: &[App] = &[
    app("com.example.browser", "Brave Browser", true),
    app("com.example.chat", "Slack", true),
    app("com.example.agent", "T3 Code", true),
    app("com.example.terminal", "Ghostty", false),
    app("com.example.editor", "Zed", false),
    app("com.example.notes", "Notes", false),
    app("com.example.mail", "Mail", false),
    app("com.example.files", "Finder", false),
    app("com.example.design", "Figma", false),
    app("com.example.shots", "Screenshot", false),
];

const BROWSER: usize = 0;
const EDITOR: usize = 4;
const FILES: usize = 7;
const DESIGN: usize = 8;
const SHOTS: usize = 9;

/// One clip: what the clipboard offered, from where, and when it was copied and last used.
#[derive(Debug, Clone)]
pub struct Clip {
    pub formats: Vec<RawRepresentation>,
    app: Option<usize>,
    pub copied_ms: u64,
    pub used_ms: u64,
    pub starred: bool,
}

impl Clip {
    pub fn source(&self) -> Option<IngestSourceApp> {
        self.app.map(|at| IngestSourceApp {
            bundle_id: APPS[at].bundle.to_owned(),
            name: APPS[at].name.to_owned(),
            accent_argb: Some(0xFF20_4060),
            icon_png: None,
        })
    }
}

/// Makes clips one after another. The same seed always makes the same ones.
#[derive(Debug)]
pub struct Maker {
    dice: Dice,
    words: Vocabulary,
}

impl Maker {
    pub fn new(seed: u64) -> Self {
        let mut dice = Dice::new(seed);
        Self {
            words: Vocabulary::new(&mut dice),
            dice,
        }
    }

    pub const fn words(&self) -> &Vocabulary {
        &self.words
    }

    /// `count` clips, oldest first.
    pub fn history(&mut self, count: usize) -> Vec<Clip> {
        let mut times: Vec<u64> = (0..count).map(|_| self.moment()).collect();
        times.sort_unstable();
        // No two clips are copied or used in the same millisecond, so there is one right order.
        for at in 1..times.len() {
            times[at] = times[at].max(times[at - 1] + 1);
        }
        let mut clips: Vec<Clip> = times.iter().map(|at| self.clip(*at)).collect();
        let mut taken: HashSet<u64> = times.into_iter().collect();
        for clip in clips.iter_mut().filter(|c| c.used_ms > c.copied_ms) {
            while !taken.insert(clip.used_ms) {
                clip.used_ms += 1;
            }
        }
        clips
    }

    /// A time in the working day, twice as likely in the last month.
    fn moment(&mut self) -> u64 {
        let days_ago = if self.dice.per_mille(152) {
            self.dice.below(30)
        } else {
            30 + self.dice.below(DAYS - 30)
        };
        let into_day = 8 * 3_600_000 + self.dice.below(14 * 3_600_000);
        NOW_MS - (days_ago + 1) * DAY_MS + into_day
    }

    fn clip(&mut self, copied_ms: u64) -> Clip {
        let recent = copied_ms > NOW_MS - DICTATION_DAYS * DAY_MS;
        if recent && self.dice.per_mille(640) {
            let app = self.dice.below(6) as usize;
            let text = self.dictated();
            return self.finish(copied_ms, vec![plain(&text)], app, 6);
        }
        let roll = self.dice.below(1_000);
        if roll < 139 {
            self.link(copied_ms)
        } else if roll < 236 {
            let format = RawRepresentation {
                uti: "public.png".to_owned(),
                bytes: picture(&mut self.dice, 96, 60),
            };
            self.finish(copied_ms, vec![format], SHOTS, 90)
        } else if roll < 282 {
            let text = self.code();
            self.finish(copied_ms, vec![plain(&text)], EDITOR, 217)
        } else if roll < 290 {
            let path = format!(
                "file:///Users/someone/Documents/{}.pdf",
                self.phrase(Tongue::English, 2, "-")
            );
            let format = RawRepresentation {
                uti: "public.file-url".to_owned(),
                bytes: path.into_bytes(),
            };
            self.finish(copied_ms, vec![format], FILES, 113)
        } else if roll < 293 {
            let text = format!("#{:06X}", self.dice.below(1 << 24));
            self.finish(copied_ms, vec![plain(&text)], DESIGN, 113)
        } else {
            self.text(copied_ms)
        }
    }

    fn finish(
        &mut self,
        copied_ms: u64,
        formats: Vec<RawRepresentation>,
        app: usize,
        reused_per_mille: u64,
    ) -> Clip {
        let used_ms = if self.dice.per_mille(reused_per_mille) {
            (copied_ms + self.dice.from_curve(REUSE_GAP_MS)).min(NOW_MS)
        } else {
            copied_ms
        };
        Clip {
            formats,
            app: Some(app),
            copied_ms,
            used_ms,
            starred: self.dice.per_mille(4),
        }
    }

    fn text(&mut self, copied_ms: u64) -> Clip {
        let app = self.dice.below(7) as usize;
        let length = self.dice.from_curve(TEXT_LENGTH).max(1) as usize;
        let body = self.prose(length);
        let mut formats = vec![plain(&body)];
        if APPS[app].web || self.dice.per_mille(200) {
            formats.push(RawRepresentation {
                uti: "public.html".to_owned(),
                bytes: format!("<meta charset='utf-8'><p>{body}</p>").into_bytes(),
            });
            let page = self.address();
            formats.push(source_url(&page));
        }
        self.finish(copied_ms, formats, app, 113)
    }

    fn link(&mut self, copied_ms: u64) -> Clip {
        let url = self.address();
        let mut formats = vec![
            plain(&url),
            RawRepresentation {
                uti: "public.url".to_owned(),
                bytes: url.into_bytes(),
            },
        ];
        if self.dice.per_mille(400) {
            let page = self.address();
            formats.push(source_url(&page));
        }
        self.finish(copied_ms, formats, BROWSER, 207)
    }

    fn address(&mut self) -> String {
        let host = self.word(Tongue::English);
        let path = self.phrase(Tongue::English, 3, "-");
        let id = self.dice.below(1 << 40);
        format!("https://{host}.example.com/{path}/{id:x}")
    }

    fn word(&mut self, tongue: Tongue) -> String {
        self.words.word(tongue, &mut self.dice).to_owned()
    }

    fn phrase(&mut self, tongue: Tongue, words: usize, joint: &str) -> String {
        let words: Vec<String> = (0..words).map(|_| self.word(tongue)).collect();
        words.join(joint)
    }

    /// One line, a capital, a full stop: what dictation puts on the clipboard.
    fn dictated(&mut self) -> String {
        let words = self.dice.from_curve(DICTATED_WORDS).max(2) as usize;
        capitalised(&self.phrase(Tongue::English, words, " ")) + "."
    }

    /// Sentences and paragraphs of about `length` characters.
    fn prose(&mut self, length: usize) -> String {
        let tongue = match self.dice.below(1_000) {
            0..30 => Tongue::Irish,
            30..60 => Tongue::Polish,
            60..80 => Tongue::Arabic,
            _ => Tongue::English,
        };
        let mut out = String::with_capacity(length + 16);
        let mut sentence_ends_in = 0;
        while out.len() < length {
            let word = self.words.word(tongue, &mut self.dice);
            if sentence_ends_in == 0 {
                if !out.is_empty() {
                    out.push_str(if self.dice.per_mille(150) {
                        ".\n\n"
                    } else {
                        ". "
                    });
                }
                out.push_str(&capitalised(word));
                sentence_ends_in = 4 + self.dice.below(16);
            } else {
                out.push(' ');
                out.push_str(word);
                sentence_ends_in -= 1;
            }
        }
        out
    }

    fn code(&mut self) -> String {
        let mut out = String::new();
        for _ in 0..=self.dice.below(8) {
            let [a, b, c] = [(); 3].map(|()| self.word(Tongue::English));
            let n = self.dice.below(500);
            out.push_str(&match self.dice.below(4) {
                0 => format!(
                    "pub fn {a}_{b}({c}: &str) -> Result<u64, Error> {{\n    let {b} = {c}.len() + {n};\n    Ok({b} as u64)\n}}\n"
                ),
                1 => format!(
                    "export async function {a}{n}({b}: string): Promise<void> {{\n  const {c} = await fetch({b});\n  return {c}.json();\n}}\n"
                ),
                2 => format!("SELECT {a}, count(*) FROM {b} WHERE {c} > {n} GROUP BY {a};\n"),
                _ => format!(
                    "def {a}_{b}({c}):\n    import json\n    return json.dumps({{\"{b}\": {c}, \"n\": {n}}})\n"
                ),
            });
        }
        out
    }
}

fn capitalised(words: &str) -> String {
    let mut chars = words.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().collect::<String>() + chars.as_str()
    })
}

/// Plain text as an app offers it.
pub fn plain(text: &str) -> RawRepresentation {
    RawRepresentation {
        uti: "public.utf8-plain-text".to_owned(),
        bytes: text.as_bytes().to_vec(),
    }
}

fn source_url(page: &str) -> RawRepresentation {
    RawRepresentation {
        uti: "org.chromium.source-url".to_owned(),
        bytes: page.as_bytes().to_vec(),
    }
}

/// A PNG of coloured blocks with a little noise, so it is neither trivial nor hopeless to compress.
pub fn picture(dice: &mut Dice, width: u32, height: u32) -> Vec<u8> {
    let tint = dice.next();
    let mut noise = dice.clone();
    let image = image::ImageBuffer::from_fn(width, height, |x, y| {
        let block = (tint >> ((x / 24 + y / 24 * 7) % 40)) as u8;
        let speck = if (x ^ y) & 7 == 0 {
            noise.next() as u8 & 15
        } else {
            0
        };
        image::Rgb([block ^ speck, block.wrapping_mul(3), (x / 8) as u8 ^ speck])
    });
    // Systems pack screenshots well, so storing one again gains nothing. The quick default would.
    let mut out = Cursor::new(Vec::new());
    let packed =
        PngEncoder::new_with_quality(&mut out, CompressionType::Best, FilterType::Adaptive);
    image
        .write_with_encoder(packed)
        .map_or_else(|_| Vec::new(), |()| out.into_inner())
}
