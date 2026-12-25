//! One round of timings for one area, through the same calls the app makes, checking every answer.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use serde::Serialize;
use serde_json::{Value, json};
use shelf_core::{Clock, PrivacyPolicy, SystemClock};
use shelf_protocol::{ClipItem, DeviceId, FetchState, ItemId};
use shelf_store::{
    IngestOptions, IngestOutcome, IngestSourceApp, RawRepresentation, ShelfStore,
    ingest_clipboard_items,
};
use shelf_sync::{FetchCallback, SyncNode, SyncNodeConfig, request_pairing};

use crate::Failure;
use crate::build::{DEVICE, open, rows, write_quickly};
use crate::check::Scan;
use crate::dice::Dice;
use crate::history::{CLIPS, Maker, picture, plain};
use crate::queries::{PAGE, cases};

const MIB: f64 = 1024.0 * 1024.0;

/// What one thing measured came to.
#[derive(Debug, Serialize)]
pub struct Metric {
    pub unit: &'static str,
    /// True for a speed. Everything else is better when smaller.
    pub higher_is_better: bool,
    /// The plan's aim for the slowest one in a hundred, where it has one.
    pub aim: Option<f64>,
    pub samples: Vec<f64>,
}

/// Results by name, and how many answers were compared with the slow way of getting them.
#[derive(Debug, Default, Serialize)]
pub struct Round {
    pub metrics: BTreeMap<String, Metric>,
    pub answers_checked: usize,
}

impl Round {
    fn add(&mut self, name: &str, unit: &'static str, aim: Option<f64>, value: f64) {
        self.metrics
            .entry(name.to_owned())
            .or_insert_with(|| Metric {
                unit,
                higher_is_better: unit == "MB/s",
                aim,
                samples: Vec::new(),
            })
            .samples
            .push(value);
    }

    fn check(&mut self, right: bool, what: impl FnOnce() -> String) -> Result<(), Failure> {
        self.answers_checked += 1;
        if right {
            Ok(())
        } else {
            Err(Failure::new(format!("wrong answer: {}", what())))
        }
    }
}

/// Where a round finds what it needs.
#[derive(Debug)]
pub struct Place {
    /// A built history. Never changed.
    pub history: PathBuf,
    /// An empty folder on the same disk, for whatever the round writes.
    pub scratch: PathBuf,
    /// The `shelf` command to time.
    pub shelf: PathBuf,
    pub seed: u64,
}

/// Areas this binary can time, as `make climb AREA=` takes them.
pub const AREAS: &[&str] = &[
    "search", "capture", "erase", "cli", "mcp", "sync", "fetch", "size", "memory",
];

pub fn run(area: &str, place: &Place) -> Result<Round, Failure> {
    match area {
        "search" => search(place),
        "capture" => capture(place),
        "erase" => erase(place),
        "cli" => cli(place),
        "mcp" => mcp(place),
        "sync" => two_machines(place, false),
        "fetch" => two_machines(place, true),
        "size" => size(place),
        "memory" => memory(place),
        _ => Err(Failure::new(format!(
            "no area called {area}; there is {}",
            AREAS.join(", ")
        ))),
    }
}

#[expect(clippy::disallowed_methods, reason = "home(time): timing is the point")]
fn now() -> Instant {
    Instant::now()
}

fn ms_since(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1_000.0
}

fn search(place: &Place) -> Result<Round, Failure> {
    let mut maker = Maker::new(place.seed);
    let clips = maker.history(CLIPS);
    let (items, _) = rows(&clips, None)?;
    let scan = Scan::new(&items);
    let cases = cases(maker.words(), items.len());
    let store = open(&place.history)?;
    let mut round = Round::default();
    for case in &cases {
        let found = store.search(&case.query, PAGE, case.offset)?;
        let found: Vec<ItemId> = found.items.iter().map(|item| item.id).collect();
        let expected = scan.find(&case.query, case.offset, PAGE);
        round.check(found == expected, || {
            format!("{:?} from {}", case.typed, case.offset)
        })?;
    }
    for _ in 0..5 {
        for case in &cases {
            let start = now();
            let page = store.search(&crate::queries::parse(&case.typed), PAGE, case.offset)?;
            let took = ms_since(start);
            std::hint::black_box(page);
            // The plan asks for results in the frame of the keystroke, and allows a callback 8 ms.
            round.add(case.group, "ms", Some(8.0), took);
        }
    }
    Ok(round)
}

/// A copy of the history that may be written to. Clips' files stay behind: nothing timed reads them.
fn writable(place: &Place, name: &str) -> Result<(PathBuf, ShelfStore), Failure> {
    let dir = place.scratch.join(name);
    std::fs::create_dir_all(&dir)?;
    copy(
        &place.history.join("history.sqlite"),
        &dir.join("history.sqlite"),
    )?;
    let store = open(&dir)?;
    Ok((dir, store))
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(files): a throwaway copy, which the disk can share"
)]
fn copy(from: &Path, to: &Path) -> Result<(), Failure> {
    std::fs::copy(from, to)?;
    Ok(())
}

fn browser() -> IngestSourceApp {
    IngestSourceApp {
        bundle_id: "com.example.browser".to_owned(),
        name: "Brave Browser".to_owned(),
        accent_argb: None,
        icon_png: None,
    }
}

fn take(store: &mut ShelfStore, formats: Vec<RawRepresentation>) -> Result<ClipItem, Failure> {
    let device = DeviceId::new(DEVICE);
    match ingest_clipboard_items(
        store,
        &[formats],
        Some(&browser()),
        &PrivacyPolicy::default(),
        &device,
        &SystemClock,
        &IngestOptions::default(),
    )? {
        IngestOutcome::Stored { item, .. } => Ok(*item),
        other => Err(Failure::new(format!("not stored: {other:?}"))),
    }
}

/// Words no other clip has, so a search for one finds exactly that clip.
fn marker(dice: &mut Dice) -> String {
    format!("mark{:x}", dice.next())
}

fn web_page(text: &str) -> Vec<RawRepresentation> {
    let format = |uti: &str, bytes: String| RawRepresentation {
        uti: uti.to_owned(),
        bytes: bytes.into_bytes(),
    };
    vec![
        plain(text),
        format("public.html", format!("<p>{text}</p>")),
        format(
            "org.chromium.source-url",
            format!("https://example.com/{}", text.len()),
        ),
    ]
}

fn capture(place: &Place) -> Result<Round, Failure> {
    let (_, mut store) = writable(place, "capture")?;
    let mut dice = Dice::new(SystemClock.now_unix_ms());
    let filler = "what somebody copied out of a page they were reading ".repeat(10);
    let mut round = Round::default();
    // Opening costs once a day. Kept apart, so it does not pass for the slowest copy in a hundred.
    let start = now();
    take(&mut store, vec![plain("the first copy after opening")])?;
    round.add("first after opening", "ms", None, ms_since(start));
    let mut timed = |round: &mut Round, name: &str, formats: Vec<RawRepresentation>, word: &str| {
        let start = now();
        let item = take(&mut store, formats)?;
        let took = ms_since(start);
        round.add(name, "ms", Some(10.0), took);
        let query = crate::queries::parse(word);
        let found = store.search(&query, PAGE, 0)?;
        let newest = store.latest_item(None, None)?.map(|i| i.id);
        round.check(
            newest == Some(item.id) && found.items.first().is_some_and(|i| i.id == item.id),
            || format!("{name} was not the newest clip, or searching did not find it"),
        )
    };
    // Enough copies to meet whatever the database only does now and then.
    for _ in 0..60 {
        let word = marker(&mut dice);
        let text = format!("{word} {filler}");
        timed(&mut round, "text", vec![plain(&text)], &word)?;
        timed(&mut round, "copied again", vec![plain(&text)], &word)?;
        let word = marker(&mut dice);
        timed(
            &mut round,
            "web page",
            web_page(&format!("{word} {filler}")),
            &word,
        )?;
    }
    let shot = picture(&mut dice, 3_456, 2_234);
    for _ in 0..6 {
        // Readers stop at the end marker, so a few bytes after it make this a new picture without
        // spending most of the round packing one.
        let format = RawRepresentation {
            uti: "public.png".to_owned(),
            bytes: [shot.as_slice(), marker(&mut dice).as_bytes()].concat(),
        };
        timed(&mut round, "screenshot", vec![format], "type:image")?;
    }
    Ok(round)
}

fn erase(place: &Place) -> Result<Round, Failure> {
    let (dir, mut store) = writable(place, "erase")?;
    let mut dice = Dice::new(SystemClock.now_unix_ms());
    let mut round = Round::default();
    let mut words = Vec::new();
    for _ in 0..15 {
        let word = marker(&mut dice);
        let item = take(&mut store, web_page(&format!("{word} not for keeping")))?;
        let start = now();
        store.hide_item(item.id, &SystemClock)?;
        round.add("delete, can be undone", "ms", None, ms_since(start));
        let start = now();
        let report = store.erase_item(item.id, &SystemClock)?;
        round.add("erase for good", "ms", None, ms_since(start));
        round.check(report.unfinished.is_none(), || {
            format!("the erase did not finish: {:?}", report.unfinished)
        })?;
        round.check(store.get_item(item.id)?.is_none(), || {
            "an erased clip is still there".to_owned()
        })?;
        words.push(word);
    }
    for path in files_under(&dir)? {
        let raw = std::fs::read(&path)?;
        let unpacked = zstd::stream::decode_all(raw.as_slice()).unwrap_or_default();
        let left = [&raw, &unpacked]
            .iter()
            .any(|bytes| words.iter().any(|w| contains(bytes, w.as_bytes())));
        round.check(!left, || {
            format!("erased text is still in {}", path.display())
        })?;
    }
    Ok(round)
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    let first = needle.first().copied().unwrap_or(0);
    let mut from = 0;
    while let Some(at) = hay[from..].iter().position(|b| *b == first) {
        from += at;
        if hay[from..].starts_with(needle) {
            return true;
        }
        from += 1;
    }
    false
}

fn files_under(dir: &Path) -> Result<Vec<PathBuf>, Failure> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            out.extend(files_under(&path)?);
        } else {
            out.push(path);
        }
    }
    Ok(out)
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(process): times the command and waits for it"
)]
fn command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    Command::new(program)
}

fn shelf(place: &Place, args: &[&str]) -> Command {
    let mut cmd = command(&place.shelf);
    cmd.env_remove("SHELF_AGENT")
        .env("SHELF_DATA_DIR", place.scratch.join("cli"))
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::piped());
    cmd
}

fn cli(place: &Place) -> Result<Round, Failure> {
    let (_, store) = writable(place, "cli")?;
    let newest = |typed: &str| -> Result<ItemId, Failure> {
        let page = store.search(&crate::queries::parse(typed), 1, 0)?;
        page.items
            .first()
            .map(|i| i.id)
            .ok_or_else(|| Failure::new("the history is empty"))
    };
    let first = [
        newest("")?,
        newest("")?,
        newest("the")?,
        newest("type:link")?,
    ];
    let mut round = Round::default();
    let runs: [(&str, &[&str]); 4] = [
        ("latest", &["latest"]),
        ("list", &["list"]),
        ("search the", &["search", "the"]),
        ("search type:link", &["search", "type:link"]),
    ];
    for _ in 0..20 {
        let start = now();
        let help = shelf(place, &["--help"]).output()?;
        round.add("--help, for scale", "ms", None, ms_since(start));
        round.check(help.status.success(), || "--help failed".to_owned())?;
        for ((name, args), id) in runs.iter().zip(first) {
            let start = now();
            let out = shelf(place, args).output()?;
            let took = ms_since(start);
            round.add(name, "ms", Some(5.0), took);
            round.check(first_line_is(&out.stdout, id), || {
                format!(
                    "shelf {name} said {:?} {:?}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                )
            })?;
        }
    }
    Ok(round)
}

/// Whether a printed list starts with `id`, which is shown as its first digits.
fn first_line_is(printed: &[u8], id: ItemId) -> bool {
    let text = String::from_utf8_lossy(printed);
    let digits = id.to_uuid_string().replace('-', "");
    text.split_whitespace()
        .next()
        .is_some_and(|word| word.len() >= 8 && digits.starts_with(&word.replace('-', "")))
}

struct Server {
    child: Child,
    answers: BufReader<std::process::ChildStdout>,
    asked: u64,
}

impl Server {
    fn start(place: &Place) -> Result<Self, Failure> {
        let mut child = shelf(place, &["mcp", "serve"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let answers = BufReader::new(
            child
                .stdout
                .take()
                .ok_or_else(|| Failure::new("the MCP server has no output"))?,
        );
        Ok(Self {
            child,
            answers,
            asked: 0,
        })
    }

    fn ask(&mut self, method: &str, params: &Value) -> Result<Value, Failure> {
        self.asked += 1;
        let question =
            json!({ "jsonrpc": "2.0", "id": self.asked, "method": method, "params": params });
        let pipe = self
            .child
            .stdin
            .as_mut()
            .ok_or_else(|| Failure::new("the MCP server has no input"))?;
        pipe.write_all(format!("{question}\n").as_bytes())?;
        let mut line = String::new();
        self.answers.read_line(&mut line)?;
        let mut answer: Value = serde_json::from_str(&line)?;
        if answer.get("result").is_none() {
            return Err(Failure::new(format!("{method} answered {answer}")));
        }
        Ok(answer["result"].take())
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        drop(self.child.wait());
    }
}

fn mcp(place: &Place) -> Result<Round, Failure> {
    let (_, store) = writable(place, "cli")?;
    let newest = store
        .latest_item(None, None)?
        .ok_or_else(|| Failure::new("the history is empty"))?;
    let mut server = Server::start(place)?;
    server.ask(
        "initialize",
        &json!({ "protocolVersion": "2025-11-25", "capabilities": {},
                 "clientInfo": { "name": "climb", "version": "1" } }),
    )?;
    let mut round = Round::default();
    let calls = [
        ("latest", "shelf_latest", json!({})),
        ("search the", "shelf_search", json!({ "query": "the" })),
        (
            "search type:link",
            "shelf_search",
            json!({ "query": "type:link" }),
        ),
    ];
    for turn in 0..60 {
        let start = now();
        server.ask("ping", &json!({}))?;
        round.add("ping, for scale", "ms", None, ms_since(start));
        for (name, tool, arguments) in &calls {
            let start = now();
            let answer = server.ask(
                "tools/call",
                &json!({ "name": tool, "arguments": arguments }),
            )?;
            let took = ms_since(start);
            // The first call opens the database. Every later one is the case the plan aims at.
            if turn > 0 {
                round.add(name, "ms", Some(1.0), took);
            }
            let text = answer["content"][0]["text"].as_str().unwrap_or("");
            let right = answer["isError"] != true
                && if *name == "latest" {
                    first_line_is(text.as_bytes(), newest.id)
                } else {
                    text.lines().count() > 5
                };
            round.check(right, || format!("{tool} answered {answer}"))?;
        }
    }
    Ok(round)
}

fn size(place: &Place) -> Result<Round, Failure> {
    let mut round = Round::default();
    let store = open(&place.history)?;
    let clips = store.count_items(None)?;
    round.check(clips == CLIPS as u64, || format!("{clips} clips"))?;
    let database = std::fs::metadata(store.db_path())?.len() as f64;
    round.add("database", "MB", None, database / 1e6);
    round.add(
        "database, each clip",
        "bytes",
        None,
        database / clips as f64,
    );
    let (dir, mut store) = writable(place, "size")?;
    store.trim_memory()?;
    let grown = |dir: &Path| -> Result<f64, Failure> {
        Ok(std::fs::metadata(dir.join("history.sqlite"))?.len() as f64)
    };
    let before = grown(&dir)?;
    let mut maker = Maker::new(place.seed + 1);
    for clip in maker.history(200) {
        take(&mut store, clip.formats)?;
    }
    store.trim_memory()?;
    round.add(
        "growth, each new clip",
        "bytes",
        None,
        (grown(&dir)? - before) / 200.0,
    );
    Ok(round)
}

fn memory(place: &Place) -> Result<Round, Failure> {
    let (_, mut store) = writable(place, "memory")?;
    let words = Maker::new(place.seed);
    let mut round = Round::default();
    let base = memory_mib()?;
    round.add("before opening", "MB", None, base);
    for _ in 0..2 {
        for case in cases(words.words(), CLIPS) {
            store.search(&case.query, PAGE, case.offset)?;
        }
    }
    round.add("after 400 searches", "MB", None, memory_mib()?);
    let mut dice = Dice::new(3);
    for _ in 0..50 {
        let word = marker(&mut dice);
        take(&mut store, web_page(&format!("{word} {word}")))?;
    }
    round.add("after 50 copies", "MB", None, memory_mib()?);
    store.trim_memory()?;
    round.add("after trimming", "MB", None, memory_mib()?);
    Ok(round)
}

/// Memory this process alone is charged for: what Activity Monitor calls Memory on a Mac, private
/// pages on Linux. Neither counts pages of the database file that the system can drop.
fn memory_mib() -> Result<f64, Failure> {
    let pid = std::process::id().to_string();
    let bad = || Failure::new("could not read this process's memory");
    if cfg!(target_os = "macos") {
        let out = command("/usr/bin/footprint")
            .args(["-f", "bytes", &pid])
            .output()?;
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let bytes = text
            .split("Footprint: ")
            .nth(1)
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|n| n.parse::<f64>().ok())
            .ok_or_else(bad)?;
        Ok(bytes / MIB)
    } else {
        let mut text = String::new();
        std::fs::File::open("/proc/self/smaps_rollup")?.read_to_string(&mut text)?;
        let kib: f64 = text
            .lines()
            .filter(|line| line.starts_with("Anonymous:") || line.starts_with("Swap:"))
            .filter_map(|line| line.split_whitespace().nth(1)?.parse::<f64>().ok())
            .sum();
        if kib > 0.0 {
            Ok(kib / 1024.0)
        } else {
            Err(bad())
        }
    }
}

/// Two whole Shelfs on this machine, paired, talking over loopback.
fn two_machines(place: &Place, fetching: bool) -> Result<Round, Failure> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .max_blocking_threads(4)
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let mut stores = Vec::new();
        let mut nodes = Vec::new();
        for name in ["here", "there"] {
            let (dir, store) = writable(place, name)?;
            let config = SyncNodeConfig::loopback(dir, DeviceId::new(name), name);
            nodes.push(SyncNode::start(config).await?);
            stores.push(store);
        }
        for (me, other) in [(0, 1), (1, 0)] {
            let ticket = nodes[other].pairing_ticket(None, &[])?;
            let own = nodes[me].endpoint_id();
            let peer = request_pairing(&stores[me], own, &ticket, None, "climb", &SystemClock)?;
            stores[me].approve_peer(&peer.endpoint_id, "climb", &SystemClock)?;
        }
        nodes[0].sync_now(None).await?;
        let mut round = Round::default();
        if fetching {
            fetch(place, &mut round, &mut stores, &nodes).await?;
        } else {
            sync(&mut round, &mut stores, &nodes).await?;
        }
        for node in &nodes {
            node.shutdown().await;
        }
        Ok(round)
    })
}

async fn sync(
    round: &mut Round,
    stores: &mut [ShelfStore],
    nodes: &[SyncNode],
) -> Result<(), Failure> {
    let mut dice = Dice::new(SystemClock.now_unix_ms());
    for _ in 0..25 {
        let word = marker(&mut dice);
        let start = now();
        let item = take(&mut stores[0], web_page(&format!("{word} from here")))?;
        nodes[0].sync_now(None).await?;
        let query = crate::queries::parse(&word);
        let there = stores[1].search(&query, PAGE, 0)?;
        round.add(
            "copy here, see it there",
            "ms",
            Some(1_000.0),
            ms_since(start),
        );
        round.check(
            there.items.len() == 1 && there.items[0].id == item.id,
            || "the clip did not arrive".to_owned(),
        )?;
        let same = item
            .representations
            .iter()
            .all(|rep| stores[1].has_stored_blob(rep.blob_hash).unwrap_or(false));
        round.check(same, || "its content did not arrive".to_owned())?;
    }
    Ok(())
}

async fn fetch(
    place: &Place,
    round: &mut Round,
    stores: &mut [ShelfStore],
    nodes: &[SyncNode],
) -> Result<(), Failure> {
    let mut dice = Dice::new(SystemClock.now_unix_ms());
    for (name, megabytes) in [("4 MB file", 4), ("200 MB file", 200)] {
        for turn in 0..if megabytes > 10 { 2 } else { 10 } {
            let path = place.scratch.join(format!("{megabytes}-{turn}.bin"));
            let mut bytes = vec![0u8; megabytes * 1_000_000];
            for piece in bytes.chunks_mut(8) {
                piece.copy_from_slice(&dice.next().to_le_bytes()[..piece.len()]);
            }
            write_quickly(&path, &bytes)?;
            let url = RawRepresentation {
                uti: "public.file-url".to_owned(),
                bytes: format!("file://{}", path.display()).into_bytes(),
            };
            let item = take(&mut stores[0], vec![url])?;
            nodes[0].sync_now(None).await?;

            let first_byte = Arc::new(Mutex::new(None));
            let seen = Arc::clone(&first_byte);
            let start = now();
            let watch: FetchCallback = Arc::new(move |_, state| {
                if matches!(state, FetchState::Fetching { received_bytes, .. } if received_bytes > 0)
                {
                    seen.lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .get_or_insert_with(|| ms_since(start));
                }
            });
            let state = nodes[1].fetch_item(item.id, &watch).await;
            let whole = ms_since(start);
            round.check(state == FetchState::Done, || format!("{state:?}"))?;
            let copies = stores[1].local_file_paths(&item);
            let same = copies.len() == 1 && std::fs::read(&copies[0])? == bytes;
            round.check(same, || "the bytes that arrived are different".to_owned())?;
            let first = *first_byte.lock().unwrap_or_else(PoisonError::into_inner);
            if megabytes > 10 {
                let first = first.ok_or_else(|| Failure::new("no progress was reported"))?;
                round.add("click to first byte", "ms", Some(100.0), first);
                let speed = megabytes as f64 / (whole / 1_000.0);
                round.add(&format!("{name}, speed"), "MB/s", None, speed);
            } else {
                round.add(&format!("{name}, click to here"), "ms", None, whole);
            }
        }
    }
    Ok(())
}
