//! What Shelf does when it is used: the real app, worker and store, a pretend desktop, and keys and
//! clicks sent the way the window would send them.

use std::sync::Arc;
use std::time::Duration;

use rune::{Env, Key, KeyEvent, Mods, Runtime};
use shelf_core::{Clock, FakeClock, PrivacyPolicy};
use shelf_platform::{
    ActiveAppInfo, ClipboardBackend, ClipboardRepresentation, FakePlatform, KeyMove,
};
use shelf_protocol::{ClipItem, DeviceId, FetchState, ItemId};
use shelf_store::{
    IngestOptions, IngestOutcome, IngestSourceApp, RawRepresentation, ShelfStore, StoreConfig,
    ingest_clipboard_items,
};

use crate::away::{Away, Whereabouts};
use crate::desktop::Desktop;
use crate::notice::{Notice, WhyNot};
use crate::site_icons::tests::Sites;
use crate::site_icons::{Lookup, Net};
use crate::state::{Panel, ShelfState};
use crate::worker::{Content, Purpose, ShelfWorker, WorkerCommand, WorkerEvent};

mod chosen;
mod kept;
mod random;

const TEXT: &str = "public.utf8-plain-text";
const SIZE: (f32, f32) = (1440.0, crate::theme::SHELF_HEIGHT);
/// The app in front when [`FakePlatform`] starts.
const EDITOR: i32 = 4242;

fn device() -> DeviceId {
    DeviceId::new("local:test")
}

/// A second hand on the same store, as an agent or sync would be.
struct Elsewhere {
    dir: tempfile::TempDir,
    store: ShelfStore,
    clock: Arc<FakeClock>,
    net: Net,
    busy_wait: Option<Duration>,
}

impl Elsewhere {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = ShelfStore::open(&StoreConfig::new(dir.path().into()), device()).unwrap();
        Self {
            dir,
            store,
            clock: Arc::new(FakeClock::new(1_766_586_000_000)),
            net: Net {
                // No test reaches a real website.
                lookup: Lookup::Fixed(Arc::new(|_| None)),
                ..Net::real()
            },
            busy_wait: None,
        }
    }

    fn with_busy_wait(mut self, wait: Duration) -> Self {
        self.store.set_busy_wait_for_test(wait).unwrap();
        self.busy_wait = Some(wait);
        self
    }

    fn copy(&mut self, items: &[&[(&str, &[u8])]]) -> ItemId {
        self.clock.advance(1_000);
        let raw: Vec<Vec<RawRepresentation>> = items
            .iter()
            .map(|reps| {
                reps.iter()
                    .map(|(uti, bytes)| RawRepresentation {
                        uti: (*uti).to_owned(),
                        bytes: bytes.to_vec(),
                    })
                    .collect()
            })
            .collect();
        let app = IngestSourceApp {
            bundle_id: "dev.zed.Zed".to_owned(),
            name: "Zed".to_owned(),
            accent_argb: None,
            icon_png: None,
        };
        let outcome = ingest_clipboard_items(
            &mut self.store,
            &raw,
            Some(&app),
            &PrivacyPolicy::default(),
            &device(),
            self.clock.as_ref(),
            &IngestOptions::default(),
        )
        .unwrap();
        match outcome {
            IngestOutcome::Stored { item, .. } => item.id,
            other => panic!("not stored: {other:?}"),
        }
    }

    fn copy_text(&mut self, text: &str) -> ItemId {
        self.copy(&[&[(TEXT, text.as_bytes())]])
    }

    fn item(&self, id: ItemId) -> ClipItem {
        self.store.get_item(id).unwrap().unwrap()
    }

    fn is_listed(&self, id: ItemId) -> bool {
        self.item(id).deleted_at_ms.is_none()
    }

    fn lose_bytes(&self, id: ItemId) {
        for rep in self.item(id).representations {
            self.store.drop_stored_blob_for_test(rep.blob_hash).unwrap();
        }
    }

    fn worker(&self) -> ShelfWorker {
        let dir = self.dir.path().into();
        ShelfWorker::spawn_with_busy_wait(
            dir,
            device(),
            self.clock.clone(),
            self.net.clone(),
            self.busy_wait,
        )
        .unwrap()
    }

    /// Starts the app on this store with the shelf open and settled.
    fn open_shelf(self) -> Rig {
        let mut rig = self.start();
        rig.toggle();
        rig.settle();
        rig
    }

    fn start(self) -> Rig {
        self.start_with(false)
    }

    /// With `drawn_menus`, Shelf draws its own menus, as it must on Linux.
    fn start_with(self, drawn_menus: bool) -> Rig {
        let desk = FakePlatform::new();
        let (worker, fake, clock) = (self.worker(), desk.clone(), self.clock.clone());
        let rt = crate::turns::report_slow_ones(crate::app(crate::spec()))
            .in_window_popup_menus(drawn_menus)
            .init(move || {
                let mut state = ShelfState::headless_base();
                state.panel = Panel::Closed;
                state.desktop = Desktop::fake(&fake);
                state.clock = clock;
                state.start_capture(Box::new(fake), &worker);
                state.worker = Some(worker);
                state.start_search();
                state
            })
            .headless_runtime(SIZE, Env::default());
        let mut rig = Rig {
            rt,
            desk,
            other: self,
        };
        rig.settle();
        rig
    }
}

struct Rig {
    rt: Runtime<ShelfState>,
    desk: FakePlatform,
    other: Elsewhere,
}

impl Rig {
    fn turn(&mut self) {
        std::thread::park_timeout(Duration::from_millis(4));
        self.rt.frame(1.0 / 60.0);
    }

    /// Runs a single UI frame without sleeping.
    fn step(&mut self) {
        self.rt.frame(1.0 / 60.0);
    }

    /// Runs until the worker has gone quiet, however slow the machine is.
    fn settle(&mut self) {
        for _ in 0..4 {
            self.await_worker();
            self.step();
        }
    }

    fn turns(&mut self, count: usize) {
        for _ in 0..count {
            self.turn();
        }
    }

    /// Waits until the worker has done what it was asked, unless something keeps it from that.
    fn await_worker(&self) {
        let (say, done) = std::sync::mpsc::channel();
        if let Some(worker) = &self.rt.state.worker {
            worker.send(WorkerCommand::SayWhenDone(say));
            done.recv_timeout(Duration::from_secs(1)).ok();
        }
    }

    #[track_caller]
    fn until(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
        for _ in 0..1_500 {
            if done(self) {
                return;
            }
            self.turn();
        }
        panic!("never happened: {what}; {:?}", self.rt.state);
    }

    /// Lets time go by. The worker sleeps in real time, so it is woken to look at the clock.
    fn pass(&self, ms: u64) {
        self.other.clock.advance(ms);
        if let Some(worker) = &self.rt.state.worker {
            worker.send(WorkerCommand::RefreshStatus);
        }
    }

    /// Whether the person was told, once, that the clip is copied and theirs to paste.
    fn says_paste_yourself(&self) -> bool {
        if cfg!(target_os = "macos") {
            return self.rt.state.notice == Some(Notice::PasteYourself)
                && self.rt.state.panel == Panel::NoticeBar;
        }
        // A bar would take the keyboard, and with it the paste keys they are told to press.
        self.desk.asked_to_paste() == 1 && !self.rt.state.is_open()
    }

    fn toggle(&mut self) {
        self.other.clock.advance(1_000);
        self.rt.update(|s, tx| s.toggle_shelf(None, tx));
        self.rt.update(|s, tx| s.handle_focus_change(true, tx));
    }

    /// The window left the screen, so the app behind it has the keyboard again.
    fn lose_focus(&mut self) {
        self.rt.update(|s, tx| s.handle_focus_change(false, tx));
    }

    fn key(&mut self, key: Key, mods: Mods) {
        self.rt.key(KeyEvent { key, mods });
    }

    fn press(&mut self, key: Key) {
        self.key(key, Mods::default());
        self.rt.frame(1.0 / 60.0);
    }

    fn command(&mut self, ch: char) {
        let mods = Mods {
            cmd: true,
            ..Mods::default()
        };
        self.key(Key::Command(ch), mods);
    }

    fn type_text(&mut self, text: &str) {
        for ch in text.chars() {
            self.key(Key::Text(ch.to_string()), Mods::default());
        }
    }

    fn selected(&self) -> Option<ItemId> {
        self.rt.state.list.selected()
    }

    fn order(&self) -> Vec<ItemId> {
        self.rt.state.list.slots().iter().map(|s| s.id).collect()
    }

    fn clipboard_text(&self) -> String {
        let items = self.desk.clipboard_items();
        let rep = items.iter().flatten().find(|r| r.uti == TEXT);
        rep.map_or_else(String::new, |r| String::from_utf8(r.bytes.clone()).unwrap())
    }

    /// Something outside Shelf changed the store and said so.
    fn announce_change(&self) {
        let ev = shelf_cli::ipc::ShelfNotifyEvent::SyncUpdated;
        assert!(shelf_cli::ipc::notify_listener(self.other.dir.path(), &ev));
        // `notify_listener` ACKs on the socket thread before the IPC callback thread forwards the
        // event into `worker.tx`; yield briefly so a subsequent `settle()` observes it.
        std::thread::park_timeout(Duration::from_millis(12));
    }
}

fn abc() -> (Elsewhere, [ItemId; 3]) {
    let mut other = Elsewhere::new();
    let ids = ["alpha", "bravo", "charlie"].map(|t| other.copy_text(t));
    (other, ids)
}

#[test]
fn a_clip_arriving_while_open_never_changes_what_return_pastes() {
    let mut other = Elsewhere::new();
    for n in 0..12 {
        other.copy_text(&format!("older {n}"));
    }
    let bravo = other.copy_text("bravo");
    let charlie = other.copy_text("charlie");
    let mut rig = other.open_shelf();
    assert_eq!(rig.selected(), Some(charlie));
    rig.press(Key::Right);
    assert_eq!(rig.selected(), Some(bravo));
    let bravo_at = |rig: &Rig| rig.rt.find(&bravo.to_string()).unwrap().0;
    let before = bravo_at(&rig);

    let newer = rig.other.copy_text("put by an agent");
    rig.announce_change();
    rig.until("the new clip is listed", |r| r.order().contains(&newer));
    rig.settle();

    assert_eq!(rig.selected(), Some(bravo));
    assert!(
        (bravo_at(&rig) - before).abs() < 1.0,
        "the strip moved under the person"
    );
    rig.press(Key::Enter);
    rig.until("it is on the clipboard", |r| r.clipboard_text() == "bravo");
}

#[test]
fn starring_or_copying_again_leaves_every_card_in_its_place() {
    let (other, [alpha, bravo, charlie]) = abc();
    let mut rig = other.open_shelf();
    rig.press(Key::Right);
    rig.command('s');
    rig.settle();
    assert!(rig.other.item(bravo).is_saved);
    assert_eq!(rig.order(), [charlie, bravo, alpha]);

    rig.other.copy_text("alpha");
    rig.announce_change();
    rig.settle();
    assert_eq!(rig.order(), [charlie, bravo, alpha]);

    rig.toggle();
    rig.settle();
    rig.toggle();
    rig.settle();
    assert_eq!(rig.order()[0], alpha, "the next open shows the true order");
}

#[test]
fn return_pressed_before_the_search_answers_pastes_what_was_searched_for() {
    let (other, _) = abc();
    let mut rig = other.open_shelf();
    rig.type_text("bravo");
    // No frame and no waiting: the answer cannot have arrived.
    rig.key(Key::Enter, Mods::default());
    assert_eq!(rig.clipboard_text(), "");
    rig.until("the searched-for clip is on the clipboard", |r| {
        r.clipboard_text() == "bravo"
    });
}

#[test]
fn return_right_after_opening_pastes_the_clip_copied_a_moment_ago() {
    let (other, _) = abc();
    let mut rig = other.start();
    rig.other.copy_text("just now");
    // In production `shelf-cli` notifies `shelf.sock`; zero-work open relies on that signal.
    rig.announce_change();
    rig.settle();
    rig.toggle();
    rig.key(Key::Enter, Mods::default());
    rig.until("the newest clip is on the clipboard", |r| {
        r.clipboard_text() == "just now"
    });
}

#[test]
fn a_clip_whose_bytes_are_missing_is_never_pasted_as_its_label() {
    let (other, [_, _, charlie]) = abc();
    other.lose_bytes(charlie);
    let mut rig = other.open_shelf();
    let before = rig.desk.change_count().unwrap();
    rig.press(Key::Enter);
    rig.until("Shelf says why", |r| {
        r.rt.state.notice == Some(Notice::NotDone(Purpose::Paste, WhyNot::NotHere))
    });
    assert!(rig.rt.state.is_open(), "the reason has to be readable");
    assert_eq!(rig.desk.change_count().unwrap(), before);
    assert_eq!(rig.desk.paste_count(), 0);
}

#[test]
fn paste_keys_go_at_once_when_the_app_is_in_front_and_shelf_has_left() {
    let (other, _) = abc();
    let mut rig = other.open_shelf();
    rig.press(Key::Enter);
    rig.until("the panel has gone", |r| !r.rt.state.is_open());
    assert_eq!(
        rig.desk.paste_count(),
        0,
        "Shelf still had the keyboard and would have pasted into itself"
    );
    rig.lose_focus();
    assert_eq!(rig.desk.paste_count(), 1, "no timer needed");
}

#[test]
fn paste_keys_are_not_sent_to_the_wrong_app() {
    let (other, _) = abc();
    let mut rig = other.open_shelf();
    // Another app takes the front as the panel closes. Said before the key is pressed, because the
    // worker can answer within the same frame.
    rig.desk.set_frontmost_app(Some(ActiveAppInfo {
        bundle_id: "com.example.other".to_owned(),
        name: "Other".to_owned(),
        pid: EDITOR + 1,
        icon_png: None,
    }));
    rig.press(Key::Enter);
    rig.until("the clip is on the clipboard", |r| {
        r.clipboard_text() == "charlie"
    });
    rig.lose_focus();
    assert_eq!(rig.desk.last_activated_pid(), Some(EDITOR));
    for _ in 0..20 {
        rig.other.clock.advance(20);
        for _ in 0..12 {
            rig.turn();
        }
    }
    assert!(rig.says_paste_yourself(), "it has to be seen");
    assert_eq!(rig.desk.paste_count(), 0);
}

#[test]
fn without_permission_the_clip_is_copied_and_shelf_says_so_after_closing() {
    let (other, _) = abc();
    let mut rig = other.open_shelf();
    rig.desk.set_accessibility(false);
    rig.press(Key::Enter);
    rig.until("the clip is on the clipboard", |r| {
        r.clipboard_text() == "charlie"
    });
    rig.lose_focus();
    rig.turn();
    assert_eq!(rig.desk.paste_count(), 0);
    if cfg!(target_os = "linux") {
        // The Linux backend says it with a desktop notification. Twice would be once too often.
        assert!(!rig.rt.state.is_open());
        return;
    }
    assert_eq!(rig.rt.state.notice, Some(Notice::MayNotPressKeys));
    assert_eq!(rig.rt.state.panel, Panel::NoticeBar);
    let seen = format!("{:?}", rig.rt.accessibility_json());
    assert!(seen.contains("to paste."), "{seen}");
}

#[test]
fn three_copied_files_are_pasted_as_three() {
    let mut other = Elsewhere::new();
    let url = |n: u8| format!("file:///tmp/{n}.txt").into_bytes();
    let (a, b, c) = (url(1), url(2), url(3));
    const FILE: &str = "public.file-url";
    let id = other.copy(&[
        &[(FILE, &a), (TEXT, b"1.txt")],
        &[(FILE, &b), (TEXT, b"2.txt")],
        &[(FILE, &c), (TEXT, b"3.txt")],
    ]);
    let worker = other.worker();
    let ask = |plain_only| {
        worker.send(WorkerCommand::LoadContent {
            id,
            plain_only,
            purpose: Purpose::Paste,
        });
        for _ in 0..500 {
            std::thread::park_timeout(Duration::from_millis(4));
            for ev in worker.drain_events() {
                if let WorkerEvent::Content {
                    content: answer, ..
                } = ev
                {
                    return answer;
                }
            }
        }
        panic!("no answer")
    };
    let rep = |uti: &str, bytes: &[u8]| ClipboardRepresentation {
        uti: uti.to_owned(),
        bytes: bytes.to_vec(),
    };
    assert_eq!(
        ask(false),
        Content::Ready(vec![
            vec![rep(FILE, &a), rep(TEXT, b"1.txt")],
            vec![rep(FILE, &b), rep(TEXT, b"2.txt")],
            vec![rep(FILE, &c), rep(TEXT, b"3.txt")],
        ])
    );
    assert_eq!(
        ask(true),
        Content::Ready(vec![vec![rep(TEXT, b"1.txt\n2.txt\n3.txt")]])
    );
}

#[test]
fn a_deleted_clip_comes_back_to_its_place_and_is_erased_only_after_the_window() {
    let (other, [alpha, bravo, charlie]) = abc();
    let mut rig = other.open_shelf();
    rig.press(Key::Right);
    let cmd = Mods {
        cmd: true,
        ..Mods::default()
    };
    rig.key(Key::Backspace, cmd);
    rig.rt.frame(1.0 / 60.0);
    assert_eq!(rig.order(), [charlie, alpha], "gone at once");
    assert_eq!(rig.rt.state.notice, Some(Notice::Deleted));
    rig.until("the store hid it", |r| !r.other.is_listed(bravo));

    // Closing and opening again does not end the chance to undo.
    rig.toggle();
    rig.toggle();
    assert_eq!(rig.rt.state.notice, Some(Notice::Deleted));
    rig.command('z');
    rig.until("the store has it again", |r| r.other.is_listed(bravo));
    rig.settle();
    assert_eq!(rig.order(), [charlie, bravo, alpha]);
    assert_eq!(rig.selected(), Some(bravo));

    rig.key(Key::Backspace, cmd);
    let told = |r: &Rig| {
        let ops = r.other.store.sync_ops_since(0, 100).unwrap();
        ops.iter().any(|(_, op)| {
            op.item_id == bravo
                && matches!(op.kind, shelf_protocol::SyncOpKind::TombstoneItem { .. })
        })
    };
    rig.settle();
    assert!(!told(&rig), "nothing is sent while it can be undone");
    rig.pass(12_000);
    rig.until("it is erased and the deletion recorded", |r| told(r));
    rig.command('z');
    rig.settle();
    assert_eq!(rig.order(), [charlie, alpha], "too late");
}

#[test]
fn every_clip_can_be_reached_and_memory_stays_flat() {
    let mut other = Elsewhere::new();
    let oldest = other.copy_text("the very first");
    for n in 0..400 {
        other.copy_text(&format!("clip number {n}"));
    }
    let mut rig = other.open_shelf();
    let mut steps = 0;
    while rig.selected() != Some(oldest) {
        rig.press(Key::PageDown);
        rig.turn();
        steps += 1;
        assert!(steps < 1_000, "stuck at {:?}", rig.rt.state);
    }
    assert_eq!(rig.rt.state.list.len(), 401);
    rig.settle();
    let held = |r: &Rig| {
        let slots = r.rt.state.list.slots();
        slots.iter().filter(|s| s.card.is_some()).count()
    };
    assert!(held(&rig) < 230, "{} full cards held", held(&rig));

    rig.press(Key::Home);
    rig.settle();
    assert_eq!(rig.rt.state.list.selected_index(), Some(0));
    assert!(
        rig.rt.state.list.slots()[..5]
            .iter()
            .all(|s| s.card.is_some()),
        "cards let go on the way are loaded again"
    );
}

#[test]
fn end_reaches_the_oldest_clip_from_anywhere() {
    let mut other = Elsewhere::new();
    let oldest = other.copy_text("the very first");
    for n in 0..200 {
        other.copy_text(&format!("clip number {n}"));
    }
    let mut rig = other.open_shelf();
    rig.press(Key::End);
    rig.until("the oldest clip is selected", |r| {
        r.selected() == Some(oldest) && r.rt.find(&oldest.to_string()).is_some()
    });
}

#[test]
fn arrows_walk_through_what_was_searched_for() {
    let mut other = Elsewhere::new();
    let one = other.copy_text("apple one");
    other.copy_text("pear");
    let two = other.copy_text("apple two");
    let mut rig = other.open_shelf();
    rig.type_text("apple");
    rig.until("two results", |r| r.order() == [two, one]);
    rig.press(Key::Right);
    assert_eq!(rig.selected(), Some(one));
    rig.press(Key::Up);
    assert_eq!(rig.selected(), Some(two));
}

#[test]
fn screenshot_keys_do_not_paste() {
    let (other, _) = abc();
    let mut rig = other.open_shelf();
    let mods = Mods {
        cmd: true,
        shift: true,
        ..Mods::default()
    };
    for ch in ['3', '4', '5', '#', '$', '%', '£'] {
        rig.key(Key::Command(ch), mods);
    }
    rig.settle();
    assert_eq!(rig.clipboard_text(), "");
    rig.command('3');
    rig.until("⌘3 still pastes the third clip", |r| {
        r.clipboard_text() == "alpha"
    });
}

#[test]
fn a_click_pastes_the_card_under_the_pointer_even_if_the_list_just_grew() {
    let (other, [_, bravo, _]) = abc();
    let mut rig = other.open_shelf();
    let key = bravo.to_string();
    rig.rt.click(&key);
    assert_eq!(rig.selected(), Some(bravo));
    rig.other.copy_text("newer");
    rig.announce_change();
    rig.settle();
    rig.rt.click(&key);
    rig.until("bravo is on the clipboard", |r| {
        r.clipboard_text() == "bravo"
    });
}

/// A shelf whose newest clip has its bytes on a MacBook. `arrive` puts them here.
struct Remote {
    rig: Rig,
    id: ItemId,
    kept: Vec<(std::path::PathBuf, Vec<u8>)>,
}

impl Remote {
    fn new() -> Self {
        let (other, [_, _, id]) = abc();
        let blob = |rep: &shelf_protocol::RepresentationMeta| {
            let path = other.store.blobs().blob_path(rep.blob_hash);
            let bytes = other.store.content(id, rep.blob_hash).unwrap().unwrap();
            (path, bytes)
        };
        let kept = other.item(id).representations.iter().map(blob).collect();
        other.lose_bytes(id);
        let mut rig = other.open_shelf();
        rig.rt.update(move |s, _| {
            s.list.edit_card(id, |card| {
                assert!(card.away.is_some(), "the store says the bytes are missing");
                card.away = Some(Away {
                    device: Some("MacBook".to_owned()),
                    missing_bytes: 7,
                });
            });
        });
        Self { rig, id, kept }
    }

    fn answer(&mut self, state: FetchState) {
        let id = self.id;
        self.rig.rt.update(move |s, tx| {
            s.on_event(WorkerEvent::FetchUpdate { id, state }, tx);
        });
    }

    fn arrive(&mut self) {
        for (path, bytes) in &self.kept {
            shelf_store::durable::write_atomic(path, bytes).unwrap();
        }
        self.answer(FetchState::Done);
    }

    /// Return, then the answer the worker gives at once because nothing is paired here, replaced
    /// by the first progress a real device would send.
    fn ask(&mut self) {
        self.rig.press(Key::Enter);
        self.rig.settle();
        self.answer(FetchState::Fetching {
            received_bytes: 0,
            total_bytes: 7,
        });
    }

    fn whereabouts(&self) -> Whereabouts<'_> {
        self.rig.rt.state.whereabouts(self.id)
    }
}

#[test]
fn a_fetch_that_lands_at_once_pastes_and_a_slow_one_waits_for_a_second_return() {
    let mut quick = Remote::new();
    quick.ask();
    quick.rig.other.clock.advance(400);
    quick.arrive();
    quick
        .rig
        .until("it pastes", |r| r.clipboard_text() == "charlie");

    let mut slow = Remote::new();
    slow.ask();
    slow.rig.other.clock.advance(600);
    slow.arrive();
    slow.rig.settle();
    assert_eq!(slow.rig.clipboard_text(), "", "never paste late");
    assert!(slow.rig.rt.state.is_open());
    assert_eq!(slow.rig.rt.state.notice, Some(Notice::Landed));
    slow.rig.press(Key::Enter);
    slow.rig
        .until("Return pastes it", |r| r.clipboard_text() == "charlie");
}

#[test]
fn moving_on_or_closing_while_a_clip_is_fetched_means_it_is_not_pasted() {
    let mut moved = Remote::new();
    moved.ask();
    moved.rig.press(Key::Right);
    moved.arrive();
    moved.rig.settle();
    assert_eq!(moved.rig.clipboard_text(), "");

    let mut closed = Remote::new();
    closed.ask();
    closed.rig.toggle();
    assert!(
        matches!(closed.whereabouts(), Whereabouts::Coming { .. }),
        "closing does not cancel"
    );
    closed.arrive();
    closed.rig.settle();
    assert_eq!(closed.rig.clipboard_text(), "");
    assert_eq!(closed.whereabouts(), Whereabouts::Here);
}

#[test]
fn a_second_return_during_a_long_fetch_cancels_it() {
    let mut remote = Remote::new();
    remote.ask();
    remote.rig.press(Key::Enter);
    assert!(
        matches!(remote.whereabouts(), Whereabouts::Coming { .. }),
        "a quick double press is not a change of mind"
    );
    remote.rig.other.clock.advance(600);
    remote.rig.press(Key::Enter);
    assert!(matches!(remote.whereabouts(), Whereabouts::Away(_)));
    remote.answer(FetchState::Fetching {
        received_bytes: 3,
        total_bytes: 7,
    });
    assert!(
        matches!(remote.whereabouts(), Whereabouts::Away(_)),
        "progress already on its way does not start it again"
    );
}

#[test]
fn a_clip_asked_for_while_its_device_is_off_waits_until_return_or_delete_ends_it() {
    let mut remote = Remote::new();
    remote.ask();
    remote.answer(FetchState::Offline);
    assert!(matches!(remote.whereabouts(), Whereabouts::Offline(_)));
    remote.rig.other.clock.advance(600);
    remote.rig.press(Key::Enter);
    assert!(matches!(remote.whereabouts(), Whereabouts::Away(_)));
    remote.answer(FetchState::Offline);
    assert!(
        matches!(remote.whereabouts(), Whereabouts::Away(_)),
        "a late answer does not start it waiting again"
    );
}

#[test]
fn a_file_fetched_from_another_device_is_pasted_from_where_it_landed() {
    let mut other = Elsewhere::new();
    let path = other.dir.path().join("a report.txt");
    let id = other.copy(&[&[(
        "public.file-url",
        format!("file://{}", path.display()).as_bytes(),
    )]]);
    let mut item = other.item(id);
    // The same clip as another device would describe it.
    let mut far = Elsewhere::new();
    item.origin_device = DeviceId::new("linux:0123456789abcdef");
    let shelf_protocol::ItemDetails::File(ref mut files) = item.details else {
        panic!("not a file clip: {item:?}")
    };
    files.entries[0].path = "/home/ana/a report.txt".to_owned();
    let content: Vec<_> = item
        .representations
        .iter()
        .map(|rep| {
            let bytes = other.store.content(item.id, rep.blob_hash);
            far.store
                .blobs()
                .stage_blob(&bytes.unwrap().unwrap())
                .unwrap()
        })
        .collect();
    let op = shelf_protocol::SyncOp {
        op_id: ItemId::from_unix_ms(1, [9; 10]),
        hlc: shelf_protocol::Hlc {
            wall_ms: item.updated_at_ms,
            counter: 0,
            device_id: item.origin_device.clone(),
        },
        item_id: id,
        kind: shelf_protocol::SyncOpKind::InsertItem {
            item: Box::new(item),
        },
    };
    let clock = far.clock.clone();
    far.store
        .apply_remote_sync_ops_batch(&[(1, op)], &content, clock.as_ref())
        .unwrap();

    let asked = |far: &Elsewhere| {
        let worker = far.worker();
        worker.send(WorkerCommand::LoadContent {
            id,
            plain_only: false,
            purpose: Purpose::Paste,
        });
        for _ in 0..500 {
            std::thread::park_timeout(Duration::from_millis(4));
            for ev in worker.drain_events() {
                if let WorkerEvent::Content {
                    content: answer, ..
                } = ev
                {
                    return answer;
                }
            }
        }
        panic!("no answer")
    };
    assert_eq!(asked(&far), Content::NotHere, "only the path is here");

    let part = shelf_store::ContentPart::File(0);
    let shelf_store::PartialAccess::Open(partial) = far.store.open_partial(id, part).unwrap()
    else {
        panic!("the transfer could not start")
    };
    let mut partial = partial.read().unwrap();
    partial.append(b"the report").unwrap();
    let received = partial.finish().unwrap();
    assert!(far.store.publish(id, &received).unwrap());
    let landed = far.store.local_file_paths(&far.item(id));
    let Content::Ready(items) = asked(&far) else {
        panic!("still not here")
    };
    let url = String::from_utf8(items[0][0].bytes.clone()).unwrap();
    assert_eq!(items[0][0].uti, "public.file-url");
    assert!(url.ends_with("a%20report.txt"), "{url}");
    assert_eq!(landed.len(), 1);
    assert!(!url.contains("/home/ana"), "{url}");
}

/// A device that asks to be paired, with a key made of `byte`.
fn waiting_device(byte: &str) -> shelf_store::SyncPeerRecord {
    shelf_store::SyncPeerRecord {
        endpoint_id: byte.repeat(32),
        name: "MacBook".to_owned(),
        addrs: Vec::new(),
        relay_url: None,
        last_pulled_seq: 0,
        last_pushed_seq: 0,
        last_seen_ms: None,
        created_at_ms: 1,
        revoked: false,
        approved_at_ms: None,
        last_error: None,
    }
}

#[test]
fn a_waiting_device_is_let_in_only_by_a_person() {
    let (other, _) = abc();
    let mut rig = other.open_shelf();
    let peer = waiting_device("ab");
    let clock = rig.other.clock.clone();
    let ask = |rig: &Rig| rig.other.store.request_peer(&peer, "agent", clock.as_ref());
    ask(&rig).unwrap();
    rig.announce_change();
    rig.until("the request shows", |r| r.rt.find("pairing").is_some());
    let code = rig.rt.state.pairing[0].code.clone();
    let said = format!("{:?}", rig.rt.accessibility_json());
    assert!(said.contains(&code), "the code is on screen");

    rig.rt.click("refuse");
    rig.until("it is forgotten", |r| {
        r.other.store.list_pending_peers().unwrap().is_empty()
    });
    assert!(rig.other.store.list_sync_peers(false).unwrap().is_empty());
}

#[test]
fn a_clip_that_is_gone_or_edited_elsewhere_is_not_fetched_again() {
    for state in [FetchState::Gone, FetchState::Changed] {
        let mut remote = Remote::new();
        remote.answer(state);
        remote.rig.press(Key::Enter);
        assert_eq!(remote.rig.rt.state.notice, Some(Notice::CannotFetch));
        assert!(!matches!(remote.whereabouts(), Whereabouts::Coming { .. }));
        assert_eq!(remote.rig.clipboard_text(), "");
    }
}

/// The whole life of the panel, as [`Panel`] states it.
#[test]
fn the_shelf_closes_when_asked_or_when_its_keyboard_is_taken_and_never_otherwise() {
    let (other, _) = abc();
    let mut rig = other.start();
    let mut step = |what: &str, now: Panel| {
        rig.rt.update(|s, tx| match what {
            "press" => s.toggle_shelf(None, tx),
            "keyboard comes" => s.handle_focus_change(true, tx),
            "keyboard goes" => s.handle_focus_change(false, tx),
            other => panic!("{other}"),
        });
        assert_eq!(rig.rt.state.panel, now, "after {what}");
    };
    // News about the keyboard from before it was opened.
    step("keyboard goes", Panel::Closed);
    step("keyboard comes", Panel::Closed);

    step("press", Panel::Waiting);
    step("keyboard goes", Panel::Waiting);
    step("keyboard comes", Panel::Open);
    step("keyboard goes", Panel::Closed);

    step("press", Panel::Waiting);
    step("keyboard comes", Panel::Open);
    step("press", Panel::Closing);
    step("keyboard comes", Panel::Closing);
    step("keyboard goes", Panel::Closed);

    // Opened again before the keyboard had gone. That loss is the old one.
    step("press", Panel::Waiting);
    step("keyboard comes", Panel::Open);
    step("press", Panel::Closing);
    step("press", Panel::Waiting);
    step("keyboard goes", Panel::Waiting);
    step("keyboard comes", Panel::Open);
    step("press", Panel::Closing);
    step("keyboard goes", Panel::Closed);

    // Where the keyboard never comes, a press still closes it.
    step("press", Panel::Waiting);
    step("press", Panel::Closed);
}

/// The shelf as it is on Linux: it sees the shortcut's keys, and has to work out for itself whether
/// a window that takes the keyboard means to keep it.
struct OnLinux {
    rig: Rig,
    /// Since the machine started. The time of day is no use for telling presses apart.
    now_ms: u64,
}

impl OnLinux {
    fn new() -> Self {
        let mut rig = abc().0.start();
        let desk = rig.desk.clone();
        rig.rt
            .update(|s, _| s.desktop = Desktop::fake(&desk).with_key_watch(&desk));
        Self {
            rig,
            now_ms: 5_000_000,
        }
    }

    fn pass(&mut self, ms: u64) {
        self.now_ms += ms;
        self.rig.pass(ms);
        self.rig.await_worker();
        self.rig.step();
    }

    fn key(&self, down: bool, is_modifier: bool) {
        self.rig.desk.simulate_key(KeyMove {
            at_ms: self.now_ms,
            keycode: if is_modifier { 37 } else { 56 },
            down,
            is_modifier,
        });
    }

    /// The shortcut's key ran `shelf toggle`, or without `by_key` a script did.
    fn command(&mut self, by_key: bool) {
        let event = shelf_cli::ipc::ShelfNotifyEvent::ToggleShelf {
            activation_token: None,
            pressed_at_ms: by_key.then_some(self.now_ms),
        };
        let dir = self.rig.other.dir.path();
        assert!(shelf_cli::ipc::notify_listener(dir, &event));
        // Wait for the IPC callback thread to forward the socket event into `worker.tx`.
        for _ in 0..3 {
            std::thread::park_timeout(Duration::from_millis(8));
            self.rig.await_worker();
            self.rig.step();
        }
        self.rig.settle();
    }

    fn focus(&mut self, comes: bool) {
        self.rig.rt.update(|s, tx| s.handle_focus_change(comes, tx));
    }

    fn open(&mut self) {
        self.command(true);
        self.focus(true);
        assert_eq!(self.panel(), Panel::Open);
    }

    fn panel(&self) -> Panel {
        self.rig.rt.state.panel
    }

    fn typed(&self) -> &str {
        &self.rig.rt.state.search_edit.text
    }
}

#[test]
fn a_held_key_toggles_once_and_another_press_toggles_back() {
    let mut shelf = OnLinux::new();
    shelf.open();
    shelf.pass(500);
    shelf.command(true);
    assert_eq!(shelf.panel(), Panel::Open, "still the same press");
    shelf.pass(30);
    // Somebody sets the clock back by an hour. The keys do not care.
    let clock = &shelf.rig.other.clock;
    clock.set(clock.now_unix_ms() - 3_600_000);
    shelf.command(true);
    assert_eq!(shelf.panel(), Panel::Open, "still the same press");
    shelf.key(false, false);
    shelf.pass(400);
    shelf.command(true);
    shelf.key(false, false);
    shelf.pass(20);
    assert_eq!(shelf.panel(), Panel::Closing, "a second press");
}

/// Ctrl and Shift may stay down between presses. Only the letter says that a press is over.
#[test]
fn three_taps_with_the_modifiers_kept_down_open_close_and_open() {
    let mut shelf = OnLinux::new();
    shelf.open();
    shelf.pass(80);
    shelf.key(false, false);
    shelf.pass(320);
    shelf.command(true);
    assert_eq!(shelf.panel(), Panel::Open, "the letter is still down");
    shelf.pass(80);
    shelf.key(false, false);
    shelf.pass(20);
    assert_eq!(shelf.panel(), Panel::Closing);
    shelf.focus(false);
    shelf.pass(300);
    shelf.open();
}

#[test]
fn closing_waits_for_the_letter_but_not_for_ever() {
    let mut shelf = OnLinux::new();
    shelf.open();
    shelf.pass(80);
    shelf.key(false, false);
    shelf.pass(1_000);
    shelf.command(true);
    // Held on, it repeats, and all of that is one press.
    shelf.pass(500);
    for _ in 0..5 {
        shelf.command(true);
        shelf.pass(30);
        assert_eq!(shelf.panel(), Panel::Open);
    }
    // Where its coming up is never seen, the shelf closes all the same.
    for _ in 0..60 {
        shelf.pass(20);
    }
    assert_eq!(shelf.panel(), Panel::Closing);
}

#[test]
fn a_script_that_toggles_twice_has_toggled_twice() {
    let mut shelf = OnLinux::new();
    shelf.command(false);
    assert!(shelf.rig.rt.state.is_open());
    shelf.command(false);
    assert!(!shelf.rig.rt.state.is_open());
}

/// The shortcut's letter often comes up long after its modifiers. Until then X11 repeats it into
/// the window that has the keyboard by then.
#[test]
fn a_letter_held_since_before_the_shelf_opened_types_nothing() {
    let mut shelf = OnLinux::new();
    shelf.open();
    shelf.rig.type_text("bbb");
    shelf.key(false, false);
    shelf.rig.type_text("b");
    shelf.rig.settle();
    assert_eq!(shelf.typed(), "");
    // Shift for a capital letter is no letter yet.
    shelf.key(true, true);
    shelf.key(true, false);
    shelf.rig.type_text("H");
    shelf.key(false, false);
    shelf.key(true, false);
    shelf.rig.type_text("i");
    shelf.rig.settle();
    assert_eq!(shelf.typed(), "Hi");
}

/// `wl-copy` and `wl-paste` open a window for a moment, which takes the keyboard and gives it back.
#[test]
fn on_linux_a_window_that_has_the_keyboard_for_a_moment_does_not_close_the_shelf() {
    let mut shelf = OnLinux::new();
    shelf.open();
    for _ in 0..3 {
        shelf.focus(false);
        assert_eq!(shelf.panel(), Panel::Waiting);
        shelf.pass(100);
        shelf.focus(true);
        shelf.pass(1_000);
        assert_eq!(shelf.panel(), Panel::Open);
    }
    shelf.focus(false);
    shelf.pass(150);
    assert_eq!(shelf.panel(), Panel::Waiting);
    shelf.pass(100);
    assert_eq!(shelf.panel(), Panel::Closed, "the person went elsewhere");
}

/// As from GNOME's overview, which keeps the keyboard. Without it neither Escape nor a click
/// elsewhere would take the shelf away.
#[test]
fn on_linux_a_shelf_that_gets_no_keyboard_asks_again_and_then_closes() {
    let mut shelf = OnLinux::new();
    shelf.command(true);
    let me = i32::try_from(std::process::id()).unwrap();
    shelf.pass(300);
    assert_eq!(shelf.panel(), Panel::Waiting);
    assert_eq!(shelf.rig.desk.last_activated_pid(), Some(me), "asked again");
    for _ in 0..10 {
        shelf.pass(300);
    }
    assert_eq!(shelf.panel(), Panel::Closed);
}

#[test]
fn a_screen_reader_hears_one_label_a_card_which_is_chosen_and_whether_switches_are_on() {
    let (other, [_, bravo, _]) = abc();
    let mut rig = other.open_shelf();
    rig.press(Key::Right);
    let options = rig.rt.elements();
    let cards = options.iter().filter(|e| e.role == "option").count();
    assert_eq!(cards, 3);

    let tree = format!("{:?}", rig.rt.accessibility_json());
    for said in ["alpha. Text from Zed", "bravo. Text from Zed"] {
        assert_eq!(tree.matches(said).count(), 1, "{said} once in {tree}");
    }
    let said = rig
        .rt
        .find_by_role("option", "bravo. Text from Zed, just now");
    assert_eq!(
        said.unwrap().key.as_deref(),
        Some(bravo.to_string().as_str())
    );

    rig.command(',');
    rig.settle();
    let before = rig.rt.state.agent_policy.allow_read;
    // Navigate the Settings rail with arrow keys: General -> History -> Agents -> control -> Space.
    assert_eq!(
        rig.rt.state.settings_page,
        crate::state::SettingsPage::General
    );
    rig.press(Key::Down);
    rig.press(Key::Down);
    assert_eq!(
        rig.rt.state.settings_page,
        crate::state::SettingsPage::Agents
    );
    rig.press(Key::Right);
    rig.press(Key::Text(" ".to_owned()));
    rig.settle();
    assert_eq!(rig.rt.state.agent_policy.allow_read, !before);
    rig.press(Key::Escape);
    rig.press(Key::Escape);
    assert!(!rig.rt.state.is_open(), "Escape goes back a step at a time");
}

/// Every scene at every size, theme and text size: nothing pressable off the edge or squashed, no
/// key used twice, and no complaint from Rune's own accessibility audit.
#[test]
fn every_scene_lays_out_cleanly_at_every_size() {
    for (name, scene) in crate::fixtures::SCENES {
        let sizes: &[(f32, f32)] = if name.starts_with("stack") {
            &[(crate::theme::STACK_WIDTH, crate::theme::STACK_HEIGHT)]
        } else {
            &[
                (900.0, crate::theme::SHELF_HEIGHT),
                (1440.0, crate::theme::SHELF_HEIGHT),
                (3440.0, crate::theme::SHELF_HEIGHT),
            ]
        };
        for &(width, height) in sizes {
            for text_scale in [1.0, 1.5, 2.0] {
                let mut rt = crate::app(crate::spec())
                    .init(|| {
                        let mut state = ShelfState::default();
                        scene(&mut state);
                        state
                    })
                    .headless_runtime((width, height), Env::default());
                rt.set_system_text_scale(text_scale);
                for _ in 0..3 {
                    rt.frame(1.0 / 60.0);
                }
                let case = format!("{name} at {width}x{height}, text at {text_scale}");
                let issues = rt.a11y_audit();
                let issues: Vec<_> = issues
                    .iter()
                    .map(|i| (&i.key, &i.role, &i.detail))
                    .collect();
                assert!(issues.is_empty(), "{case}: {issues:?}");
                if *name == "pages" && width > 3_000.0 {
                    // With the conditional 2-row footer, the picture size stays readable even at 200% text.
                    let size = rt.elements().iter().any(|e| {
                        let text = e.text.as_deref();
                        text.is_some_and(|text| text.starts_with("2880"))
                    });
                    assert!(size, "{case}");
                }
                let too_wide = rt.overflow_warnings();
                assert!(too_wide.is_empty(), "{case}: {too_wide:?}");
                for e in rt.elements() {
                    assert!(!e.path.contains("#dup"), "{case}: {} twice", e.path);
                    let (right, bottom) = (e.rect[0] + e.rect[2], e.rect[1] + e.rect[3]);
                    if e.key.as_deref() == Some("open-page") {
                        // Beside the page it opens, however wide the display.
                        let text_ends = 20.0 + 860.0 * text_scale;
                        assert!(right <= text_ends + 1.0, "{case}: at {:?}", e.rect);
                    }
                    if e.path.contains("preview-facts") {
                        assert!(right <= width, "{case}: {:?} runs off", e.text);
                        let machine_twice = *name == "address-away"
                            && e.text.as_deref().is_some_and(|text| text.contains(" on "));
                        assert!(!machine_twice, "{case}: {:?}", e.text);
                    }
                    if e.role == "menu" {
                        let is_in = e.rect[1] >= 0.0 && bottom <= height && right <= width;
                        assert!(is_in, "{case}: the menu is at {:?}", e.rect);
                    }
                    if e.role != "button" && e.role != "switch" {
                        continue;
                    }
                    // Horizontally scrolled filter chips may sit past the viewport until scrolled.
                    if e.path.contains("filter-scroll") || e.path.contains("scope-scroll") {
                        continue;
                    }
                    let (x, w, h) = (e.rect[0], e.rect[2], e.rect[3]);
                    assert!(
                        x >= 0.0 && x + w <= width + 0.5 && h >= 20.0,
                        "{case}: {:?} is at {:?}",
                        e.key,
                        e.rect
                    );
                }
            }
        }
    }
}

fn rep(uti: &str, bytes: &[u8]) -> ClipboardRepresentation {
    ClipboardRepresentation {
        uti: uti.to_owned(),
        bytes: bytes.to_vec(),
    }
}

impl Rig {
    /// Another app wrote the clipboard, and the system told Shelf.
    fn hear_copy(&mut self) {
        self.other.clock.advance(1_000);
        self.rt.update(|s, _| s.on_clipboard_change());
    }

    fn excerpts(&self) -> Vec<String> {
        let slots = self.rt.state.list.slots();
        let cards = slots.iter().filter_map(|s| s.card.as_ref());
        cards.map(|c| c.excerpt.clone()).collect()
    }
}

#[test]
fn an_app_that_is_slow_to_hand_over_a_copy_holds_up_nothing() {
    let (other, [_, bravo, _]) = abc();
    let mut rig = other.open_shelf();
    let slow = rig.rt.state.turns.slow;
    rig.desk.set_read_delay(Duration::from_millis(400));
    rig.desk
        .simulate_user_copy(vec![rep(TEXT, b"slow to arrive")], None);
    rig.hear_copy();
    rig.type_text("bravo");
    rig.until("the search answers first", |r| r.order() == [bravo]);
    assert!(rig.other.store.count_items(None).unwrap() == 3);
    rig.press(Key::Escape);
    rig.until("the copy arrives", |r| {
        r.excerpts().iter().any(|e| e == "slow to arrive")
    });
    assert!(
        rig.rt.state.turns.slow < slow + 5,
        "only debug-build frames were slow, never 400 ms of waiting"
    );
}

#[test]
fn a_copy_made_with_the_shelf_open_or_in_two_steps_is_kept() {
    let (other, _) = abc();
    let mut rig = other.open_shelf();
    let later = vec![vec![rep(TEXT, b"cleared, then written")]];
    rig.desk.simulate_clear_then_write(later, None, 1);
    rig.hear_copy();
    rig.until("it is kept", |r| {
        r.excerpts().iter().any(|e| e == "cleared, then written")
    });
}

#[test]
fn shelf_says_when_a_copy_was_too_large_to_keep_and_leaves_secrets_alone() {
    let (other, _) = abc();
    let mut rig = other.start();
    let missing = shelf_platform::MissingRepresentation {
        item_index: 0,
        uti: "public.tiff".to_owned(),
        reason: shelf_platform::MissingReason::TooLarge { byte_size: None },
    };
    rig.desk
        .simulate_partial_copy(vec![vec![rep(TEXT, b"a caption")]], vec![missing], None);
    rig.hear_copy();
    if !cfg!(target_os = "macos") {
        // A window shown now could take the keyboard, so it is said at the next open.
        rig.settle();
        assert!(!rig.rt.state.is_open());
        rig.toggle();
    }
    rig.until("Shelf says so", |r| {
        matches!(r.rt.state.notice, Some(Notice::NotKept(_)))
    });
    if cfg!(target_os = "macos") {
        assert_eq!(rig.rt.state.panel, Panel::NoticeBar);
    }
    rig.until("what could be read is kept", |r| {
        r.excerpts()[0] == "a caption"
    });

    let secret = vec![
        rep(TEXT, b"hunter2"),
        rep("org.nspasteboard.ConcealedType", b""),
    ];
    rig.desk.simulate_user_copy(secret, None);
    rig.hear_copy();
    rig.settle();
    assert_eq!(rig.other.store.count_items(None).unwrap(), 4);
}

#[test]
fn the_first_frame_after_opening_is_already_right() {
    let mut other = Elsewhere::new();
    let picture = {
        let mut png = std::io::Cursor::new(Vec::new());
        let pixels = image::RgbaImage::from_pixel(64, 40, image::Rgba([20, 90, 200, 255]));
        pixels.write_to(&mut png, image::ImageFormat::Png).unwrap();
        png.into_inner()
    };
    for n in 0..80 {
        other.copy_text(&format!("clip {n}"));
    }
    let shown = other.copy(&[&[("public.png", &picture)]]);
    let mut rig = other.open_shelf();
    rig.type_text("clip 7");
    rig.settle();
    rig.press(Key::PageDown);
    rig.toggle();
    rig.settle();

    // Copied with the shelf closed.
    rig.desk
        .simulate_user_copy(vec![rep(TEXT, b"the newest")], None);
    rig.hear_copy();
    rig.until("it is listed while hidden", |r| {
        r.excerpts().first().is_some_and(|e| e == "the newest")
    });

    rig.toggle();
    rig.rt.frame(1.0 / 60.0);
    let state = &rig.rt.state;
    assert_eq!(state.search_edit.text, "");
    assert_eq!(state.list.selected_index(), Some(0));
    assert_eq!(state.list.slots()[1].id, shown);
    let thumb = state.list.card(shown).unwrap().thumb_hash.unwrap();
    assert!(state.thumbs.get(thumb).is_some(), "no picture pops in");
}

#[test]
fn a_slow_turn_of_the_main_thread_is_reported() {
    let (other, _) = abc();
    let mut rig = other.start();
    let before = rig.rt.state.turns.slow;
    rig.rt
        .update(|_, _| std::thread::park_timeout(Duration::from_millis(12)));
    assert_eq!(rig.rt.state.turns.slow, before + 1);
}

const RTF: &str = "public.rtf";

fn command() -> Mods {
    Mods {
        cmd: true,
        ..Mods::default()
    }
}

/// Three clips, the middle one with formatting.
fn abc_with_formatting() -> (Elsewhere, [ItemId; 3]) {
    let mut other = Elsewhere::new();
    let alpha = other.copy_text("alpha");
    let bravo = other.copy(&[&[(TEXT, b"bravo"), (RTF, b"{\\rtf1 bravo}")]]);
    let charlie = other.copy_text("charlie");
    (other, [alpha, bravo, charlie])
}

impl Rig {
    fn right_click(&mut self, id: ItemId) {
        let (x, y) = self.rt.find(&id.to_string()).unwrap();
        self.rt.pointer_move(x, y);
        self.rt.secondary_down(x, y);
        self.rt.secondary_up(x, y);
        self.rt.frame(1.0 / 60.0);
    }

    fn menu_titles(&self) -> Vec<String> {
        let menu = self.rt.popup_menu().expect("a menu is open");
        let items = menu.entries().iter().filter_map(|e| match e {
            rune::PopupEntry::Item(item) => Some(item.title.clone()),
            _ => None,
        });
        items.collect()
    }

    fn formats(&self) -> Vec<String> {
        let items = self.desk.clipboard_items();
        let utis = items.iter().flatten().map(|r| r.uti.clone());
        utis.filter(|u| u != shelf_platform::SHELF_INTERNAL_UTI)
            .collect()
    }
}

#[test]
fn command_c_copies_the_whole_clip_and_closes_the_shelf() {
    let (other, [alpha, bravo, charlie]) = abc_with_formatting();
    let mut rig = other.open_shelf();
    rig.press(Key::Right);
    rig.command('c');
    rig.until("it is copied", |r| r.clipboard_text() == "bravo");
    rig.settle();
    assert_eq!(rig.formats(), [RTF, TEXT], "every format");
    assert_eq!(rig.rt.state.notice, None);
    assert!(!rig.rt.state.is_open());
    assert_eq!(rig.desk.paste_count(), 0);
    assert_eq!(rig.selected(), Some(bravo));
    assert_eq!(rig.order(), [charlie, bravo, alpha], "nothing moved");

    // Shelf's own write is heard like any other and is not a new clip.
    rig.hear_copy();
    rig.settle();
    assert_eq!(rig.other.store.count_items(None).unwrap(), 3);
    rig.toggle();
    rig.settle();
    assert_eq!(rig.rt.state.notice, None);
    assert_eq!(rig.order(), [bravo, charlie, alpha], "now the most recent");
}

#[test]
fn text_selected_in_the_search_box_or_the_preview_is_what_command_c_copies() {
    let (other, _) = abc_with_formatting();
    let mut rig = other.open_shelf();
    rig.type_text("brav");
    rig.settle();
    rig.key(Key::Command('a'), command());
    rig.command('c');
    rig.settle();
    assert_eq!(rig.formats(), [""; 0], "the clip was not copied");
    assert_eq!(rig.rt.state.notice, None);

    rig.press(Key::Escape);
    rig.settle();
    rig.press(Key::Text(" ".to_owned()));
    let shown = |rig: &Rig| {
        let words = rig.rt.elements();
        let word = words
            .iter()
            .find(|e| e.path.contains("preview-scroll") && e.text.as_deref() == Some("charlie"));
        word.map(|e| e.rect)
    };
    rig.until("the preview shows the clip", |r| shown(r).is_some());
    rig.settle();
    let at = shown(&rig).unwrap();
    let (x, y) = (at[0] + 10.0, at[1] + 8.0);
    for _ in 0..2 {
        rig.rt.pointer_down(x, y);
        rig.rt.pointer_up(x, y);
    }
    rig.rt.frame(1.0 / 60.0);
    rig.command('c');
    rig.settle();
    assert_eq!(rig.rt.state.notice, None, "the selected word won");
}

#[test]
fn a_right_click_menu_acts_on_the_clip_it_was_opened_on() {
    let (other, [_, bravo, charlie]) = abc_with_formatting();
    let mut rig = other.open_shelf();
    rig.right_click(bravo);
    assert_eq!(rig.selected(), Some(bravo));
    assert_eq!(
        rig.menu_titles(),
        [
            "Paste",
            "Paste as plain text",
            "Copy",
            "Copy as plain text",
            "Star",
            "Delete"
        ]
    );
    // The system menu takes the keyboard, and a new clip lands while it is up.
    rig.other.clock.advance(5_000);
    rig.lose_focus();
    assert!(rig.rt.state.is_open());
    let newer = rig.other.copy_text("newer");
    rig.announce_change();
    rig.until("it is listed", |r| r.order().contains(&newer));
    rig.rt.resolve_popup(Some("Copy as plain text")).unwrap();
    rig.rt.update(|s, tx| s.handle_focus_change(true, tx));
    rig.until("bravo is copied", |r| r.clipboard_text() == "bravo");
    assert_eq!(rig.formats(), [TEXT], "without its formatting");
    assert!(!rig.rt.state.is_open(), "copy closes the shelf");
    assert_eq!(rig.desk.paste_count(), 0);
    rig.toggle();
    rig.settle();

    // A clip that is only plain text has nothing to leave behind.
    rig.right_click(charlie);
    assert_eq!(rig.menu_titles(), ["Paste", "Copy", "Star", "Delete"]);
    rig.rt.resolve_popup(Some("Star")).unwrap();
    rig.settle();
    assert!(rig.other.item(charlie).is_saved);
    rig.right_click(charlie);
    assert_eq!(rig.menu_titles()[2], "Unstar");
    rig.rt.resolve_popup(Some("Delete")).unwrap();
    rig.until("it is hidden", |r| {
        !r.other.is_listed(charlie) && !r.order().contains(&charlie)
    });
    rig.settle();

    // Dismissed because the person went elsewhere: the shelf closes as usual.
    rig.right_click(bravo);
    rig.lose_focus();
    rig.rt.resolve_popup(None).unwrap();
    assert!(rig.rt.state.is_open());
    rig.pass(1_000);
    rig.until("the shelf closes", |r| !r.rt.state.is_open());
}

#[test]
fn a_menu_shelf_draws_itself_works_from_the_keyboard_and_is_read_out() {
    let (other, [_, bravo, _]) = abc_with_formatting();
    let mut rig = other.start_with(true);
    rig.toggle();
    rig.settle();
    rig.press(Key::Right);
    for open_with in [
        (Key::ContextMenu, Mods::default()),
        (
            Key::Function(10),
            Mods {
                shift: true,
                ..Mods::default()
            },
        ),
    ] {
        rig.key(open_with.0, open_with.1);
        rig.turn();
        rig.turn();
        let entry = rig.rt.find_by_role("menuitem", "Copy").unwrap();
        assert!(entry.rect[1] + entry.rect[3] <= SIZE.1, "on screen");
        assert!(rig.rt.a11y_audit().is_empty(), "{:?}", rig.rt.a11y_audit());
        rig.press(Key::Escape);
        rig.turn();
        assert!(rig.rt.find("card-menu").is_none());
        assert!(rig.rt.state.is_open(), "Escape closed only the menu");
    }
    rig.key(Key::ContextMenu, Mods::default());
    rig.turn();
    rig.turn();
    for _ in 0..3 {
        rig.press(Key::Down);
    }
    let read = format!("{:?}", rig.rt.accessibility_json());
    assert!(read.contains("menu/Copy"), "the lit entry is announced");
    rig.press(Key::Enter);
    rig.until("bravo is copied", |r| r.clipboard_text() == "bravo");
    assert!(!rig.rt.state.is_open(), "copy closes the shelf");
    assert_eq!(rig.desk.paste_count(), 0);
    assert_eq!(rig.selected(), Some(bravo));
}

#[test]
fn right_click_copy_closes_shelf_without_waiting_for_focus_or_pasting() {
    let (other, [_, bravo, _]) = abc_with_formatting();
    let mut rig = other.open_shelf();
    rig.right_click(bravo);
    rig.lose_focus();
    rig.rt.resolve_popup(Some("Copy")).unwrap();
    rig.until("bravo is copied", |r| r.clipboard_text() == "bravo");
    rig.settle();
    assert_eq!(rig.formats(), [RTF, TEXT], "every format");
    assert!(!rig.rt.state.is_open(), "copy closes the shelf");
    assert_eq!(rig.desk.paste_count(), 0);
    assert_eq!(rig.rt.state.notice, None);

    // Reopening after the stale keyboard wait timer expires stays open.
    rig.toggle();
    rig.pass(1_000);
    rig.settle();
    assert!(rig.rt.state.is_open());
}

#[test]
fn copy_raw_text_closes_shelf_without_pasting() {
    let (other, _) = abc();
    let mut rig = other.open_shelf();
    rig.rt
        .update(|s, tx| s.copy_raw_text("#ff00aa".to_owned(), tx));
    rig.settle();
    assert_eq!(rig.clipboard_text(), "#ff00aa");
    assert!(!rig.rt.state.is_open());
    assert_eq!(rig.desk.paste_count(), 0);
    assert_eq!(rig.rt.state.notice, None);

    rig.toggle();
    rig.settle();
    assert_eq!(rig.rt.state.notice, None);
}

#[test]
fn failed_copy_keeps_shelf_open_and_shows_notice() {
    // Local clip whose bytes were lost.
    let (other, [_, _, charlie]) = abc();
    other.lose_bytes(charlie);
    let mut rig = other.open_shelf();
    rig.command('c');
    rig.until("failure is shown", |r| {
        r.rt.state.notice == Some(Notice::NotDone(Purpose::Copy, WhyNot::NotHere))
    });
    assert!(rig.rt.state.is_open());
    assert_eq!(rig.clipboard_text(), "");
    assert_eq!(rig.desk.paste_count(), 0);

    // Away clip waiting to arrive keeps Shelf open; once it arrives it copies and closes.
    let mut remote = Remote::new();
    remote.rig.command('c');
    remote.rig.settle();
    assert!(remote.rig.rt.state.is_open());
    assert_eq!(remote.rig.rt.state.notice, Some(Notice::CopiesOnArrival));
    remote.answer(FetchState::Fetching {
        received_bytes: 1,
        total_bytes: 7,
    });
    remote.arrive();
    remote
        .rig
        .until("it is copied", |r| r.clipboard_text() == "charlie");
    assert!(!remote.rig.rt.state.is_open());
    assert_eq!(remote.rig.desk.paste_count(), 0);
}

#[test]
fn copying_a_clip_from_another_device_waits_for_it_and_gives_way_to_a_newer_copy() {
    let mut remote = Remote::new();
    remote.rig.command('c');
    remote.rig.settle();
    assert_eq!(remote.rig.rt.state.notice, Some(Notice::CopiesOnArrival));
    assert_eq!(remote.rig.formats(), [""; 0], "no preview in its place");
    remote.answer(FetchState::Fetching {
        received_bytes: 1,
        total_bytes: 7,
    });
    // Closing and a long wait change nothing: this was asked for.
    remote.rig.toggle();
    remote.rig.other.clock.advance(60_000);
    remote.arrive();
    remote
        .rig
        .until("it is copied", |r| r.clipboard_text() == "charlie");

    let mut overtaken = Remote::new();
    overtaken.rig.command('c');
    overtaken.rig.settle();
    overtaken
        .rig
        .desk
        .simulate_user_copy(vec![rep(TEXT, b"something else")], None);
    overtaken.rig.hear_copy();
    overtaken.answer(FetchState::Fetching {
        received_bytes: 1,
        total_bytes: 7,
    });
    overtaken.arrive();
    overtaken.rig.settle();
    assert_eq!(overtaken.rig.clipboard_text(), "something else");
}

/// A seed clip and `count` older ones.
fn long_history(count: u64) -> Elsewhere {
    let mut other = Elsewhere::new();
    let seed = other.copy_text("seed");
    let seed = other.item(seed);
    let items: Vec<ClipItem> = (0..count)
        .map(|n| {
            let at = seed.updated_at_ms - n * 60_000 - 1;
            let mut rand = [0u8; 10];
            rand[..8].copy_from_slice(&n.to_be_bytes());
            ClipItem {
                id: ItemId::from_unix_ms(at, rand),
                created_at_ms: at,
                updated_at_ms: at,
                preview_text: format!("clip {n} about the release and what the batch size does"),
                search_text: format!("clip {n} about the release and what the batch size does"),
                content_hash: shelf_core::hash_bytes(&n.to_be_bytes()),
                ..seed.clone()
            }
        })
        .collect();
    let clock = other.clock.clone();
    other
        .store
        .insert_batch(
            &items,
            &[],
            shelf_store::DedupeMode::PreserveHistory,
            clock.as_ref(),
            false,
        )
        .unwrap();
    other
}

#[test]
fn an_empty_strip_only_says_so_once_the_history_has_been_read() {
    let other = Elsewhere::new();
    let mut state = ShelfState::headless_base();
    state.worker = Some(other.worker());
    assert!(state.is_opening(), "nothing has been read yet");
    state.notice = Some(Notice::Fatal("Shelf could not open its history".into()));
    assert!(!state.is_opening(), "and nothing ever will be");
    drop(state);
    other.clock.advance(1);
    let rig = other.open_shelf();
    let says = |words: &str| {
        let all = rig.rt.elements();
        all.iter().any(|e| e.text.as_deref() == Some(words))
    };
    assert!(says("Nothing copied yet"));
    assert!(!says("Opening your history"));
}

#[test]
fn what_a_person_waited_for_is_saved_as_times_and_nothing_else() {
    let (other, _) = abc();
    let mut rig = other.open_shelf();
    rig.rt.state.on_drawn();
    rig.press(Key::Right);
    rig.rt.state.on_drawn();
    rig.type_text("alpha");
    rig.rt.frame(1.0 / 60.0);
    // With synchronous UI-thread `MemIndex` search, the very first frame shows the results.
    rig.rt.state.on_drawn();
    let file = rig.other.dir.path().join("timings.json");
    let times = |rig: &mut Rig| -> serde_json::Value {
        rig.rt.state.save_timings();
        rig.settle();
        serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap()
    };
    let waited = times(&mut rig);
    let count = |waited: &serde_json::Value, name: &str| waited[name].as_array().unwrap().len();
    assert_eq!(
        ["open", "open_frame", "step", "search", "paste"].map(|name| count(&waited, name)),
        [1, 1, 1, 1, 0]
    );
    assert!(!waited.to_string().contains("alpha"));
}

#[test]
#[ignore = "prints timings over a 25,000-clip store; run alone with --release --nocapture"]
fn timings_over_a_long_history() {
    let other = long_history(25_000);
    let worker = other.worker();
    for count in [usize::MAX / 2, crate::state::SLICE] {
        let search = crate::worker::Search(crate::filters::FilterState::default());
        worker.send(WorkerCommand::Query {
            generation: 1,
            search,
            reading: crate::worker::Reading::More,
            from: None,
            count,
            detail: 0..0,
        });
        worker.send(WorkerCommand::LoadPictures {
            thumbs: Vec::new(),
            icons: Vec::new(),
        });
        let asked = real_time();
        while !worker
            .drain_events()
            .iter()
            .any(|ev| matches!(ev, WorkerEvent::Pictures { .. }))
        {
            std::thread::park_timeout(Duration::from_micros(200));
        }
        let waited = asked.elapsed();
        eprintln!("work asked for while {count} clips are read waits {waited:.1?}");
    }
    drop(worker);
    let mut rig = other.open_shelf();
    let timed = |rig: &mut Rig, what: &str, act: &dyn Fn(&mut Rig), done: &dyn Fn(&Rig) -> bool| {
        let (mut worst, mut turns) = (Duration::ZERO, 0);
        let whole = real_time();
        act(rig);
        while !done(rig) {
            std::thread::park_timeout(Duration::from_micros(200));
            let turn = real_time();
            rig.rt.frame(1.0 / 60.0);
            worst = worst.max(turn.elapsed());
            turns += 1;
            assert!(turns < 100_000, "never happened: {what}");
        }
        eprintln!(
            "{what}: {:.1?} in all, longest turn {worst:.1?}",
            whole.elapsed()
        );
    };
    let generation = |r: &Rig| r.rt.state.is_settled();
    timed(
        &mut rig,
        "search for a common word",
        &|r| r.type_text("release"),
        &|r| generation(r) && r.rt.state.search_edit.text == "release",
    );
    rig.press(Key::Escape);
    rig.settle();
    timed(
        &mut rig,
        "End: load all 25,001",
        &|r| r.press(Key::End),
        &|r| r.rt.state.list.selected_index() == Some(25_000),
    );
    let newer = rig.other.copy_text("newer");
    timed(
        &mut rig,
        "a clip arrives with all of them loaded",
        &|r| r.announce_change(),
        &|r| r.rt.state.list.contains(newer),
    );
    timed(&mut rig, "one step", &|r| r.press(Key::Left), &|_| true);
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(time): measures real elapsed time"
)]
fn real_time() -> std::time::Instant {
    std::time::Instant::now()
}

#[test]
fn hundreds_of_clips_arriving_at_once_leave_no_hole() {
    let (other, _) = abc();
    let mut rig = other.open_shelf();
    let chosen = rig.selected();
    for n in 0..200 {
        rig.other.copy_text(&format!("synced {n}"));
    }
    rig.announce_change();
    rig.until("all are listed", |r| r.rt.state.list.len() == 203);
    let store = &rig.other.store;
    let all = store
        .search(&shelf_core::ParsedQuery::default(), 300, 0)
        .unwrap();
    let true_order: Vec<ItemId> = all.items.iter().map(|i| i.id).collect();
    assert_eq!(rig.order(), true_order);
    assert_eq!(rig.selected(), chosen);
}

const PAGE: &str = "org.chromium.source-url";

/// Copies `text` in a browser that says it is on `page`.
fn copy_in_browser(rig: &mut Rig, text: &str, page: &str) {
    let rep = |uti: &str, bytes: &str| ClipboardRepresentation {
        uti: uti.to_owned(),
        bytes: bytes.as_bytes().to_vec(),
    };
    let app = ActiveAppInfo {
        bundle_id: "com.brave.Browser".to_owned(),
        name: "Brave Browser".to_owned(),
        pid: 77,
        icon_png: None,
    };
    rig.other.clock.advance(1_000);
    rig.desk
        .simulate_user_copy(vec![rep(TEXT, text), rep(PAGE, page)], Some(app));
    rig.rt.update(|s, _| s.on_clipboard_change());
}

fn card_of<'a>(rig: &'a Rig, text: &str) -> Option<&'a crate::model::CardItem> {
    let slots = rig.rt.state.list.slots();
    slots
        .iter()
        .filter_map(|s| s.card.as_deref())
        .find(|card| card.excerpt == text)
}

fn has_icon(rig: &Rig, text: &str) -> bool {
    let icon = card_of(rig, text).and_then(|card| card.page.as_ref()?.icon);
    icon.is_some_and(|icon| rig.rt.state.icons.get(icon).is_some())
}

fn shows(rig: &Rig, words: &str) -> bool {
    rig.rt
        .elements()
        .iter()
        .any(|el| el.text.as_deref() == Some(words))
}

#[test]
fn a_menu_taller_than_the_window_keeps_the_entry_the_keyboard_is_on_in_view() {
    let mut other = Elsewhere::new();
    let formats: &[(&str, &[u8])] = &[
        (TEXT, b"bravo"),
        (RTF, b"{\\rtf1 bravo}"),
        (PAGE, b"https://www.example.com/a"),
    ];
    other.copy(&[formats]);
    let mut rig = other.start_with(true);
    rig.rt.set_system_text_scale(2.0);
    rig.toggle();
    rig.settle();
    rig.key(Key::ContextMenu, Mods::default());
    rig.settle();
    let last = rig.rt.find_by_role("menuitem", "Delete").unwrap().rect;
    assert!(last[1] + last[3] > SIZE.1, "it all fits: {last:?}");
    for (key, entry) in [(Key::End, "Delete"), (Key::Home, "Paste")] {
        rig.press(key);
        rig.settle();
        let menu = rig.rt.find_by_role("menu", "Clip").unwrap().rect;
        let entry = rig.rt.find_by_role("menuitem", entry).unwrap().rect;
        assert!(menu[1] >= 0.0 && menu[1] + menu[3] <= SIZE.1, "{menu:?}");
        let is_in = entry[1] >= menu[1] && entry[1] + entry[3] <= menu[1] + menu[3];
        assert!(is_in, "{entry:?} in {menu:?}");
    }
}

#[test]
fn a_clip_copied_again_says_it_was_first_copied_then() {
    let mut rig = Elsewhere::new().open_shelf();
    let page = "https://www.example.com/a";
    copy_in_browser(&mut rig, "same words", page);
    rig.until("it is listed", |r| card_of(r, "same words").is_some());
    let copied = |rig: &Rig| card_of(rig, "same words").unwrap().copied.clone();
    let first = copied(&rig);
    assert!(first.starts_with("Today at "), "{first}");

    rig.toggle();
    rig.settle();
    rig.other.clock.advance(3 * 24 * 60 * 60 * 1_000);
    copy_in_browser(&mut rig, "same words", page);
    rig.settle();
    rig.toggle();
    rig.settle();
    let slot = &rig.rt.state.list.slots()[0];
    let age = crate::theme::format_age(slot.recency_ms, rig.rt.state.now_ms);
    assert_eq!(age, "now");
    let then = copied(&rig);
    let time = first.trim_start_matches("Today at ");
    assert!(then.starts_with("First copied ") && then.ends_with(time));
    assert!(!then.to_lowercase().contains("today"), "{then}");
}

#[test]
fn what_is_known_about_a_clip_is_read_out_in_one_go() {
    let mut rig = Elsewhere::new().start();
    let page = "https://xn--filte-xqa.ie/nuacht?token=secret";
    copy_in_browser(&mut rig, "Dé do bheatha", page);
    rig.until("it is listed", |r| card_of(r, "Dé do bheatha").is_some());
    rig.toggle();
    rig.settle();
    rig.press(Key::Text(" ".to_owned()));
    rig.settle();
    let said = card_of(&rig, "Dé do bheatha").unwrap().passport(None);
    let expected = "Copied from fáilte.ie/nuacht in Brave Browser, today at ";
    assert!(said.starts_with(expected), "{said}");
    assert!(said.ends_with(". 13 characters"), "{said}");
    let known = rig.rt.find_by_role("group", &said);
    assert!(known.is_ok(), "{:?}", rig.rt.accessibility_json());
    assert!(rig.rt.find_by_role("button", "Open page").is_ok());
    // Not a second time, word by word, inside the preview passport.
    let tree = format!("{:?}", rig.rt.accessibility_json());
    let bar_app_mentions = usize::from(
        rig.rt.find("scope-app").is_some()
            && rig.rt.state.invoked_app_name.as_deref() == Some("Brave Browser"),
    );
    let passport_mentions = tree.matches("Brave Browser").count() - bar_app_mentions;
    assert_eq!(passport_mentions, 1, "{tree}");
}

#[test]
fn an_address_runs_from_left_to_right_whatever_it_is_written_in() {
    let mut rig = Elsewhere::new().start();
    let page = "https://ar.example/%D8%AD%D8%A7%D9%81%D8%B8%D8%A9/%D9%85%D9%82%D8%A7%D9%84";
    copy_in_browser(&mut rig, "words", page);
    rig.until("it is listed", |r| card_of(r, "words").is_some());
    rig.toggle();
    rig.settle();
    rig.press(Key::Text(" ".to_owned()));
    rig.settle();
    // Without the marks the slash between two Arabic words runs their way, and swaps them.
    assert!(shows(&rig, "/\u{200e}حافظة/\u{200e}مقال"));
}

#[test]
fn a_clip_from_a_page_shows_its_site_and_leads_back_to_the_words() {
    let sites = Sites::open();
    let mut other = Elsewhere::new();
    other.net = sites.net.clone();
    let mut rig = other.start();
    // The person has just been there, so its icon is there before they open the shelf.
    let page = "https://www.good.example/a%20b?token=secret";
    copy_in_browser(&mut rig, "Fish & chips", page);
    rig.until("the icon has come", |r| has_icon(r, "Fish & chips"));
    assert_eq!(sites.heard(), ["www.good.example/favicon.ico"]);

    rig.toggle();
    rig.settle();
    assert!(shows(&rig, "good.example") && !shows(&rig, "Brave Browser"));
    rig.press(Key::Text(" ".to_owned()));
    rig.settle();
    assert!(shows(&rig, "/a b") && shows(&rig, "Brave Browser"));
    let all = rig
        .rt
        .elements()
        .iter()
        .filter_map(|el| el.text.clone())
        .collect::<String>();
    assert!(!all.contains("secret"));

    rig.command('o');
    rig.until("Shelf makes way for the page", |r| !r.rt.state.is_open());
    let opened = rig.rt.take_url_requests();
    assert_eq!(opened, [format!("{page}#:~:text=Fish%20%26%20chips")]);
}

#[test]
fn an_older_clip_has_its_site_asked_only_once_someone_is_looking() {
    let sites = Sites::open();
    let mut other = Elsewhere::new();
    other.net = sites.net.clone();
    let mut from = |text: &str, page: &str| {
        other.copy(&[&[(TEXT, text.as_bytes()), (PAGE, page.as_bytes())]]);
    };
    from("private", "https://wiki.private.example/");
    from("nothing there", "https://none.example/");
    from("public", "https://good.example/");
    for n in 0..60 {
        from(&format!("filler {n}"), "chrome://newtab");
    }
    from("last", "https://moved.example/");
    let mut rig = other.start();
    rig.settle();
    assert_eq!(sites.heard(), [""; 0], "nobody has looked");
    rig.toggle();
    rig.settle();
    rig.pass(500);
    rig.until("the one in view has its icon", |r| has_icon(r, "last"));
    assert!(sites.heard().iter().all(|h| !h.contains("good")));

    rig.press(Key::End);
    rig.settle();
    assert_eq!(sites.heard(), [""; 0], "they may only be passing by");
    rig.pass(500);
    rig.until("an old clip has its icon", |r| has_icon(r, "public"));
    rig.until("the site without one has answered", |r| {
        let known = r.other.store.site_icon("none.example").unwrap();
        matches!(known, shelf_store::SiteIcon::NotUntil(_))
    });
    let heard = sites.heard();
    assert!(heard.contains(&"good.example/favicon.ico".to_owned()));
    assert!(!heard.iter().any(|h| h.contains("private")), "{heard:?}");

    // Known to have none, so it is left alone for a while.
    rig.press(Key::Home);
    rig.settle();
    rig.press(Key::End);
    rig.settle();
    rig.pass(500);
    rig.settle();
    assert_eq!(sites.heard(), [""; 0]);
}

/// A paired machine sends words with an address of its choosing, and the person copies the same words
/// here, in an app that is no browser. They were never at that address.
#[test]
fn copying_what_another_machine_sent_does_not_reach_where_it_says_it_is_from() {
    let sites = Sites::open();
    let mut far = Elsewhere::new();
    let id = far.copy_text("Kind regards");
    let mut item = far.item(id);
    item.origin_device = DeviceId::new("linux:0123456789abcdef");
    item.source_url = Some("https://wiki.private.example/".to_owned());
    let mut here = Elsewhere::new();
    here.net = sites.net.clone();
    let words = far.store.content(id, item.representations[0].blob_hash);
    let words = here.store.blobs().stage_blob(&words.unwrap().unwrap());
    let op = shelf_protocol::SyncOp {
        op_id: ItemId::from_unix_ms(1, [9; 10]),
        hlc: shelf_protocol::Hlc {
            wall_ms: item.updated_at_ms,
            counter: 0,
            device_id: item.origin_device.clone(),
        },
        item_id: id,
        kind: shelf_protocol::SyncOpKind::InsertItem {
            item: Box::new(item),
        },
    };
    let clock = here.clock.clone();
    here.store
        .apply_remote_sync_ops_batch(&[(1, op)], &[words.unwrap()], clock.as_ref())
        .unwrap();
    let mut rig = here.open_shelf();
    rig.desk
        .simulate_user_copy(vec![rep(TEXT, b"Kind regards")], None);
    rig.hear_copy();
    rig.settle();
    rig.pass(500);
    rig.settle();
    assert_eq!(rig.order(), [id], "it is the same clip");
    assert_eq!(sites.heard(), [""; 0]);
}

#[test]
fn a_private_name_is_looked_up_once_and_not_every_hour_or_after_every_start() {
    let sites = Sites::open();
    let mut other = Elsewhere::new();
    other.net = sites.net.clone();
    for (words, page) in [
        ("a", "https://payroll.private.example/x"),
        ("b", "https://nowhere.example/x"),
        ("c", "http://abcdefghijklmnop.onion/x"),
    ] {
        other.copy(&[&[(TEXT, words.as_bytes()), (PAGE, page.as_bytes())]]);
    }
    let mut looked_up = Vec::new();
    for _ in 0..3 {
        let clock = other.clock.clone();
        let mut rig = other.open_shelf();
        for _ in 0..3 {
            rig.pass(500);
            rig.settle();
            rig.toggle();
            rig.settle();
            clock.advance(61 * 60 * 1_000);
            rig.toggle();
            rig.settle();
        }
        looked_up.extend(sites.looked_up());
        rig.rt.update(|s, _| s.shut_down());
        other = rig.other;
    }
    looked_up.sort();
    assert_eq!(looked_up, ["nowhere.example", "payroll.private.example"]);
    // Being there again is another matter.
    let mut rig = other.start();
    copy_in_browser(&mut rig, "d", "https://payroll.private.example/y");
    rig.until("the site is asked", |_| !sites.heard().is_empty());
}

#[test]
fn a_setting_that_cannot_be_read_is_not_taken_for_a_yes() {
    let sites = Sites::open();
    let mut other = Elsewhere::new();
    other.net = sites.net.clone();
    other.store.set_setting("show_site_icons", &"no").unwrap();
    let mut rig = other.open_shelf();
    assert!(!rig.rt.state.show_site_icons);
    copy_in_browser(&mut rig, "quiet", "https://good.example/");
    rig.until("it is listed", |r| card_of(r, "quiet").is_some());
    rig.settle();
    assert_eq!(sites.heard(), [""; 0]);
}

#[test]
fn no_website_hears_from_shelf_once_that_is_switched_off() {
    let sites = Sites::open();
    let mut other = Elsewhere::new();
    other.net = sites.net.clone();
    let mut rig = other.open_shelf();
    rig.rt.update(|s, tx| s.toggle_site_icons(tx));
    copy_in_browser(&mut rig, "quiet", "https://good.example/");
    rig.until("it is listed", |r| card_of(r, "quiet").is_some());
    rig.settle();
    rig.pass(500);
    rig.settle();
    assert_eq!(sites.heard(), [""; 0]);
    assert!(
        shows(&rig, "good.example"),
        "it still says where it is from"
    );
    let kept: Option<bool> = rig.other.store.get_setting("show_site_icons").unwrap();
    assert_eq!(kept, Some(false));
}

#[test]
fn switching_website_icons_off_drops_what_is_being_asked() {
    let sites = Sites::open();
    let mut other = Elsewhere::new();
    other.net = sites.net.clone();
    let mut rig = other.open_shelf();
    let asked = ["silent.example/favicon.ico"];
    copy_in_browser(&mut rig, "slow", "https://silent.example/");
    rig.until("the site is asked", |_| sites.heard() == asked);
    rig.rt.update(|s, tx| s.toggle_site_icons(tx));
    rig.settle();
    rig.rt.update(|s, tx| s.toggle_site_icons(tx));
    rig.settle();
    rig.pass(500);
    // Were the first request still open, the site would not be asked a second time.
    rig.until("it is asked afresh", |_| sites.heard() == asked);
}

#[test]
fn what_cannot_be_opened_offers_no_way_to() {
    let mut rig = Elsewhere::new().open_shelf();
    copy_in_browser(&mut rig, "a password page", "chrome://settings/passwords");
    rig.until("it is listed", |r| card_of(r, "a password page").is_some());
    assert!(shows(&rig, "Brave Browser"));
    let menu = |rig: &Rig| {
        let card = card_of(rig, "a password page").unwrap();
        crate::menu::CardMenu::new(card, Whereabouts::Here).actions
    };
    assert!(!menu(&rig).contains(&crate::menu::Action::OpenPage));
    rig.press(Key::Text(" ".to_owned()));
    rig.command('o');
    rig.settle();
    assert!(rig.rt.state.is_open() && !shows(&rig, "Open page"));
    assert_eq!(rig.rt.take_url_requests(), [""; 0]);
}

#[test]
fn a_second_app_does_not_start_on_the_same_history() {
    let dir = tempfile::tempdir().unwrap();
    let first = crate::only_app(dir.path()).unwrap();
    assert!(crate::only_app(dir.path()).is_err());
    drop(first);
    assert!(crate::only_app(dir.path()).unwrap().is_some());
}

#[test]
fn mem_index_drives_instant_search_facets_and_chips() {
    let mut other = Elsewhere::new();
    let _a = other.copy_text("alpha invoice note");
    let _b = other.copy_text("pub fn search_index() -> usize { 42 }");
    let _c = other.copy(&[&[
        (TEXT, b"beta link note"),
        (PAGE, b"https://github.com/fairly-certain/shelf"),
    ]]);
    let mut rig = other.open_shelf();
    assert!(rig.rt.state.mem_index.is_some());
    assert_eq!(rig.rt.state.match_count, Some(3));
    assert!(!rig.rt.state.top_apps.is_empty());
    assert!(!rig.rt.state.top_sites.is_empty());
    assert!(rig.rt.state.invoked_app_name.is_some());

    // Search executes synchronously on the UI thread with zero SQLite round-trip.
    rig.rt.update(|s, tx| {
        s.search_edit = rune::TextEdit::new("site:github.com beta");
        s.search_if_edited(tx);
    });
    assert_eq!(rig.rt.state.match_count, Some(1));
    assert_eq!(rig.rt.state.highlight_terms, vec!["beta"]);
    assert!(rig.rt.state.filters.is_narrowed());
}

#[test]
fn scope_pills_union_spaced_apps_and_esc_unwind_interactively() {
    let mut other = Elsewhere::new();
    let clock = other.clock.clone();
    let agent_meta = shelf_core::agent_source_app("claude-code");
    let agent_app = IngestSourceApp {
        bundle_id: agent_meta.bundle_id,
        name: agent_meta.name,
        accent_argb: agent_meta.accent_argb,
        icon_png: None,
    };
    let brave_app = IngestSourceApp {
        bundle_id: "com.brave.Browser".to_owned(),
        name: "Brave Browser".to_owned(),
        accent_argb: None,
        icon_png: None,
    };
    let local_text = other.copy_text("plain local note");
    let agent_id = {
        clock.advance(1_000);
        let raw = vec![vec![RawRepresentation {
            uti: TEXT.to_owned(),
            bytes: b"agent output".to_vec(),
        }]];
        match ingest_clipboard_items(
            &mut other.store,
            &raw,
            Some(&agent_app),
            &PrivacyPolicy::default(),
            &device(),
            clock.as_ref(),
            &IngestOptions::default(),
        )
        .unwrap()
        {
            IngestOutcome::Stored { item, .. } => item.id,
            other => panic!("not stored: {other:?}"),
        }
    };
    let web_id = {
        clock.advance(1_000);
        let raw = vec![vec![
            RawRepresentation {
                uti: TEXT.to_owned(),
                bytes: b"web snippet".to_vec(),
            },
            RawRepresentation {
                uti: PAGE.to_owned(),
                bytes: b"https://github.com/fairly-certain/shelf".to_vec(),
            },
        ]];
        match ingest_clipboard_items(
            &mut other.store,
            &raw,
            Some(&brave_app),
            &PrivacyPolicy::default(),
            &device(),
            clock.as_ref(),
            &IngestOptions::default(),
        )
        .unwrap()
        {
            IngestOutcome::Stored { item, .. } => item.id,
            other => panic!("not stored: {other:?}"),
        }
    };
    // Insert a clip originating on another device so `Other device` pill is shown and matches.
    let remote_id = {
        let mut far = Elsewhere::new();
        let id = far.copy_text("from laptop");
        let mut item = far.item(id);
        item.origin_device = DeviceId::new("linux:0123456789abcdef");
        item.updated_at_ms = clock.now_unix_ms() + 2_000;
        item.created_at_ms = item.updated_at_ms;
        let bytes = far
            .store
            .content(id, item.representations[0].blob_hash)
            .unwrap()
            .unwrap();
        let staged = other.store.blobs().stage_blob(&bytes).unwrap();
        let op = shelf_protocol::SyncOp {
            op_id: ItemId::from_unix_ms(item.updated_at_ms, [7; 10]),
            hlc: shelf_protocol::Hlc {
                wall_ms: item.updated_at_ms,
                counter: 0,
                device_id: item.origin_device.clone(),
            },
            item_id: id,
            kind: shelf_protocol::SyncOpKind::InsertItem {
                item: Box::new(item),
            },
        };
        other
            .store
            .apply_remote_sync_ops_batch(&[(1, op)], &[staged], clock.as_ref())
            .unwrap();
        id
    };

    let mut rig = other.start();
    rig.desk.set_frontmost_app(Some(ActiveAppInfo {
        bundle_id: "com.brave.Browser".to_owned(),
        name: "Brave Browser".to_owned(),
        pid: EDITOR,
        icon_png: None,
    }));
    rig.toggle();
    rig.settle();
    assert!(rig.rt.state.has_other_device_clips);
    assert_eq!(
        rig.rt.state.invoked_app_name.as_deref(),
        Some("Brave Browser")
    );

    // 1. Source pills (`Web`, `Other device`) compose via OR union without mutating text.
    rig.rt.click("scope-today");
    rig.rt.click("scope-web");
    rig.rt.click("scope-other-device");
    rig.settle();
    assert_eq!(rig.rt.state.search_edit.text, "");
    assert_eq!(rig.rt.state.filters.time, crate::filters::TimeScope::Today);
    assert!(
        rig.rt
            .state
            .filters
            .sources
            .contains(crate::filters::SourceBit::Web)
    );
    assert!(
        rig.rt
            .state
            .filters
            .sources
            .contains(crate::filters::SourceBit::OtherDevice)
    );
    let shown = rig.order();
    assert!(shown.contains(&web_id), "{shown:?}");
    assert!(shown.contains(&remote_id), "{shown:?}");
    assert!(!shown.contains(&agent_id), "{shown:?}");
    assert!(!shown.contains(&local_text), "{shown:?}");

    // ActorScope (`Me` / `Agents`) is mutually exclusive and ANDs with `SourceMask`.
    rig.rt.click("scope-web"); // turn off Web; keep Other device
    rig.rt.click("scope-me");
    rig.settle();
    assert_eq!(rig.rt.state.filters.actor, crate::filters::ActorScope::Me);
    assert_eq!(rig.order(), vec![remote_id]);

    // Switching to Agents replaces Me cleanly -> Agents AND Other device = none here.
    rig.rt.click("scope-agents");
    rig.settle();
    assert_eq!(
        rig.rt.state.filters.actor,
        crate::filters::ActorScope::Agent
    );
    assert!(rig.order().is_empty(), "{:?}", rig.order());

    // Turning off Other device leaves all local agent clips.
    rig.rt.click("scope-other-device");
    rig.settle();
    assert_eq!(rig.order(), vec![agent_id]);

    // Reset clears everything cleanly.
    rig.rt.click("scope-reset");
    rig.settle();
    assert!(!rig.rt.state.filters.is_narrowed());
    assert_eq!(rig.order().len(), 4);

    // 2. Clicking `In Brave Browser` toggles ON, clicking again toggles OFF, never duplicates.
    rig.rt.click("scope-app");
    rig.settle();
    assert_eq!(rig.rt.state.filters.app.as_deref(), Some("Brave Browser"));
    assert_eq!(rig.rt.state.search_edit.text, "");
    assert_eq!(rig.order(), vec![web_id]);
    rig.rt.click("scope-app");
    rig.settle();
    assert_eq!(rig.rt.state.filters.app, None);
    assert_eq!(rig.order().len(), 4);

    // 3. Pressing Esc unwinds: text -> scopes -> kind -> close.
    rig.rt.click("Code");
    rig.rt.click("scope-today");
    rig.rt.click("scope-web");
    rig.type_text("web");
    rig.settle();
    assert_eq!(rig.rt.state.search_edit.text, "web");
    assert!(rig.rt.state.filters.has_scopes());
    assert_eq!(rig.rt.state.filters.kind, crate::model::FilterTab::Code);

    rig.press(Key::Escape);
    assert_eq!(rig.rt.state.search_edit.text, "");
    assert!(rig.rt.state.filters.has_scopes());
    assert_eq!(rig.rt.state.filters.kind, crate::model::FilterTab::Code);
    assert!(rig.rt.state.is_open());

    rig.press(Key::Escape);
    assert!(!rig.rt.state.filters.has_scopes());
    assert_eq!(rig.rt.state.filters.kind, crate::model::FilterTab::Code);
    assert!(rig.rt.state.is_open());

    rig.press(Key::Escape);
    assert_eq!(rig.rt.state.filters.kind, crate::model::FilterTab::All);
    assert!(rig.rt.state.is_open());

    rig.press(Key::Escape);
    assert!(!rig.rt.state.is_open());
}

#[test]
fn deferred_thumbnail_context_events_and_staleness_wire_end_to_end() {
    let mut rig = Elsewhere::new().open_shelf();
    let temp_doc = tempfile::NamedTempFile::new().unwrap();
    shelf_store::durable::write_atomic(temp_doc.path(), b"v1").unwrap();
    let doc_path = temp_doc.path().to_string_lossy().into_owned();

    // Capture a PNG image with WindowContext (exercises deferred thumbnail + context + Copied event).
    let mut png = Vec::new();
    image::RgbaImage::from_pixel(16, 16, image::Rgba([20, 120, 220, 255]))
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .unwrap();
    let snap = shelf_platform::ClipboardSnapshot {
        change_count: 1,
        items: vec![vec![rep("public.png", &png)]],
        source_app: Some(ActiveAppInfo {
            bundle_id: "dev.zed.Zed".to_owned(),
            name: "Zed".to_owned(),
            pid: EDITOR,
            icon_png: None,
        }),
        window_context: Some(shelf_platform::WindowContext {
            window_title: Some("notes.md — shelf".to_owned()),
            document_path: Some(doc_path),
            document_url: None,
            git_repo: Some("shelf".to_owned()),
            git_branch: Some("main".to_owned()),
        }),
        ..Default::default()
    };
    rig.rt
        .state
        .worker
        .as_ref()
        .unwrap()
        .send(WorkerCommand::IngestSnapshot(snap));
    rig.settle();

    let id = rig.order()[0];
    let stored = rig.other.item(id);
    assert!(
        matches!(
            stored.details,
            shelf_protocol::ItemDetails::Image(shelf_protocol::ImageMeta {
                thumb_hash: Some(_),
                ..
            })
        ),
        "deferred thumbnail should attach cleanly: {:?}",
        stored.details
    );
    let card = rig.rt.state.list.card(id).unwrap();
    assert_eq!(
        card.context
            .as_ref()
            .and_then(|c| c.window_title.as_deref()),
        Some("notes.md — shelf")
    );

    // Paste records a Pasted event, and removing the file surfaces staleness in preview.
    rig.press(Key::Enter);
    rig.settle();
    rig.lose_focus();
    rig.settle();
    let trail = rig.other.store.item_trail(id).unwrap();
    assert_eq!(trail.paste_count, 1);

    drop(temp_doc);
    rig.toggle();
    rig.settle();
    rig.press(Key::Text(" ".to_owned()));
    rig.until("preview context loaded", |r| {
        r.rt.state.preview_trail.is_some()
    });
    assert_eq!(
        rig.rt.state.preview_staleness.as_deref(),
        Some("File moved")
    );
    assert_eq!(
        rig.rt.state.preview_trail.as_ref().map(|t| t.paste_count),
        Some(1)
    );
}

#[test]
fn socket_read_queries_hit_running_worker_and_record_audit() {
    use shelf_cli::ipc::{SocketQuery, SocketReply, query_listener};
    let mut other = Elsewhere::new();
    let alpha = other.copy_text("alpha needle query");
    let _beta = other.copy_text("beta plain clip");
    let mut rig = other.open_shelf();
    let dir = rig.other.dir.path();

    let latest = query_listener(
        dir,
        &SocketQuery::Latest {
            kind: None,
            agent: Some("test-cli".to_owned()),
        },
    )
    .expect("running worker should answer Latest over shelf.sock");
    let SocketReply::Ok { payload_json } = latest else {
        panic!("unexpected reply: {latest:?}");
    };
    let summary: shelf_cli::ops::ItemSummary = serde_json::from_str(&payload_json).unwrap();
    assert_eq!(summary.preview_text, "beta plain clip");

    let search = query_listener(
        dir,
        &SocketQuery::Search {
            text: "needle".to_owned(),
            limit: 10,
            offset: 0,
            agent: Some("test-cli".to_owned()),
        },
    )
    .expect("running worker should answer Search over shelf.sock");
    let SocketReply::Ok { payload_json } = search else {
        panic!("unexpected reply: {search:?}");
    };
    let list: shelf_cli::ops::ListResult = serde_json::from_str(&payload_json).unwrap();
    assert_eq!(list.count, 1);
    assert_eq!(list.items[0].id, alpha.to_string());

    let get = query_listener(
        dir,
        &SocketQuery::Get {
            id: alpha,
            agent: Some("test-cli".to_owned()),
        },
    )
    .expect("running worker should answer Get over shelf.sock");
    assert!(matches!(get, SocketReply::Ok { .. }));

    // Agent audit log records all 3 read queries without leaking query text.
    rig.settle();
    let audits = rig.other.store.recent_agent_audit(10).unwrap();
    assert!(audits.len() >= 3);
    assert!(
        audits
            .iter()
            .all(|a| { a.detail.as_deref().is_none_or(|d| !d.contains("needle")) })
    );
}

#[test]
fn desktop_caches_front_app_name_and_reads_caret_bounds() {
    let fake = FakePlatform::new();
    fake.set_frontmost_app(Some(ActiveAppInfo {
        bundle_id: "com.apple.TextEdit".to_owned(),
        name: "TextEdit".to_owned(),
        pid: EDITOR,
        icon_png: None,
    }));
    let expected = shelf_platform::CaretBounds {
        x: 120.0,
        y: 240.0,
        width: 2.0,
        height: 18.0,
        source: shelf_platform::CaretSource::SelectedRange,
    };
    fake.set_caret_bounds(Some(expected));
    let desktop = Desktop::fake(&fake);
    assert_eq!(desktop.front_app_name().as_deref(), Some("TextEdit"));
    assert_eq!(desktop.focused_caret_bounds(EDITOR), Some(expected));
}

#[test]
fn timings_record_close_and_paste_alongside_open_step_and_search() {
    let (other, _) = abc();
    let mut rig = other.open_shelf();
    rig.rt.state.on_drawn();
    rig.press(Key::Right);
    rig.rt.state.on_drawn();
    rig.type_text("alpha");
    rig.rt.frame(1.0 / 60.0);
    rig.rt.state.on_drawn();

    // First Escape clears the search query; second Escape closes the panel.
    rig.press(Key::Escape);
    assert!(rig.rt.state.is_open());
    rig.press(Key::Escape);
    assert!(!rig.rt.state.is_open());

    rig.toggle();
    rig.settle();
    rig.press(Key::Enter);
    rig.until("the panel has gone", |r| !r.rt.state.is_open());
    rig.lose_focus();
    assert_eq!(rig.desk.paste_count(), 1);

    let file = rig.other.dir.path().join("timings.json");
    rig.rt.state.save_timings();
    rig.settle();
    let waited: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    for key in ["open", "open_frame", "step", "search", "paste", "close"] {
        let len = waited[key]
            .as_array()
            .unwrap_or_else(|| panic!("missing timings key {key}: {waited}"))
            .len();
        assert!(len >= 1, "expected >= 1 sample for {key}, got {waited}");
    }
}

#[test]
fn open_skips_caret_probe_in_strip_and_caches_multi_pid_identities() {
    let expected = shelf_platform::CaretBounds {
        x: 120.0,
        y: 240.0,
        width: 2.0,
        height: 18.0,
        source: shelf_platform::CaretSource::SelectedRange,
    };

    let fake = FakePlatform::new();
    fake.set_caret_bounds(Some(expected));
    let desktop = Desktop::fake(&fake);
    let apps = [
        (101, "com.example.one", "AppOne"),
        (102, "com.example.two", "AppTwo"),
        (103, "com.example.three", "AppThree"),
    ];
    for (pid, bundle_id, name) in apps {
        fake.set_frontmost_app(Some(ActiveAppInfo {
            bundle_id: bundle_id.to_owned(),
            name: name.to_owned(),
            pid,
            icon_png: None,
        }));
        assert_eq!(
            desktop.app_identity_for_pid(pid),
            Some((Some(bundle_id.to_owned()), name.to_owned()))
        );
    }
    // Clear frontmost app so only cached identities can answer.
    fake.set_frontmost_app(None);
    for (pid, bundle_id, name) in apps {
        assert_eq!(
            desktop.app_identity_for_pid(pid),
            Some((Some(bundle_id.to_owned()), name.to_owned()))
        );
    }

    let mut rig = Elsewhere::new().start();
    rig.desk.set_caret_bounds(Some(expected));
    assert_eq!(rig.rt.state.view_mode, crate::state::ViewMode::Strip);
    rig.toggle();
    rig.settle();
    assert_eq!(rig.rt.state.last_caret_bounds, None);

    rig.press(Key::Escape);
    assert!(!rig.rt.state.is_open());
    rig.rt
        .update(|s, tx| s.set_view_mode(crate::state::ViewMode::Stack, tx));
    rig.toggle();
    rig.settle();
    assert_eq!(rig.rt.state.last_caret_bounds, Some(expected));
}

#[test]
fn hide_idle_timer_evicts_caches_and_cancels_on_reopen() {
    let mut other = Elsewhere::new();
    other.copy_text("plain note about release notes");
    other.copy_text("https://example.com/docs/shelf");
    other.copy_text("{\"service\":\"shelf\",\"ok\":true}");
    let newest = other.copy_text("fn main() { println!(\"hello shelf\"); }");
    let mut rig = other.open_shelf();

    rig.press(Key::Text(" ".to_owned()));
    rig.until("preview text loaded", |r| {
        r.rt.state.preview_full_text.is_some()
    });
    rig.settle();
    assert_eq!(rig.selected(), Some(newest));
    assert!(!rig.rt.state.top_apps.is_empty());

    // First Escape closes preview; second Escape hides panel.
    rig.press(Key::Escape);
    assert!(!rig.rt.state.preview_open && rig.rt.state.is_open());
    rig.press(Key::Escape);
    assert!(!rig.rt.state.is_open());
    assert!(rig.rt.state.preview_full_text.is_none());
    assert!(!rig.rt.state.top_apps.is_empty());

    // Before 9 s, idle eviction must not fire.
    rig.other.clock.advance(4_000);
    rig.turn();
    assert!(!rig.rt.state.top_apps.is_empty());

    // Reopening cancels the pending idle timer; preview cache is still warm.
    rig.toggle();
    rig.rt.update(|s, tx| {
        s.handle_key_capture(
            &KeyEvent {
                key: Key::Text(" ".to_owned()),
                mods: Mods::default(),
            },
            tx,
        );
    });
    assert!(rig.rt.state.preview_full_text.is_some());
    rig.other.clock.advance(6_000);
    rig.turn();
    assert!(!rig.rt.state.top_apps.is_empty());

    // Hide again and let the 9 s idle timer expire.
    rig.press(Key::Escape);
    rig.press(Key::Escape);
    assert!(!rig.rt.state.is_open());
    rig.other.clock.advance(9_500);
    rig.turn();
    assert!(rig.rt.state.preview_full_text.is_none());
    assert!(rig.rt.state.top_apps.is_empty());
    assert!(rig.rt.state.top_sites.is_empty());
    assert!(rig.rt.state.top_langs.is_empty());
    assert!(rig.rt.state.top_devices.is_empty());
    assert!(rig.rt.state.highlight_terms.is_empty());
    assert_eq!(rig.rt.state.thumbs.len(), 0);
    assert_eq!(rig.rt.state.icons.len(), 0);

    // Reopening after eviction still settles and displays all clips cleanly.
    rig.toggle();
    rig.settle();
    assert_eq!(rig.order().len(), 4);
    assert!(!rig.rt.state.top_apps.is_empty());
    rig.press(Key::Text(" ".to_owned()));
    rig.until("preview reloads after idle eviction", |r| {
        r.rt.state.preview_full_text.is_some()
    });
}

#[test]
fn preview_cache_restores_synchronously_evicts_lru_and_invalidates_on_mutation() {
    use std::collections::HashMap;

    let mut other = Elsewhere::new();
    let mut expected = HashMap::new();
    for i in 0..18usize {
        let text =
            format!("fn clip_{i:02}() {{\n    let value = {i};\n    println!(\"{{value}}\");\n}}");
        let id = other.copy_text(&text);
        expected.insert(id, text);
    }

    let mut rig = other.open_shelf();
    let order = rig.order();
    assert_eq!(order.len(), 18);

    rig.press(Key::Text(" ".to_owned()));
    rig.until("clip 0 preview loaded", |r| {
        r.rt.state.preview_full_text.as_deref() == Some(expected[&order[0]].as_str())
            && r.rt.state.preview_trail.is_some()
    });

    rig.press(Key::Right);
    rig.until("clip 1 preview loaded", |r| {
        r.rt.state.preview_full_text.as_deref() == Some(expected[&order[1]].as_str())
            && r.rt.state.preview_trail.is_some()
    });

    // Stepping back to clip 0 must restore cached preview text immediately without worker settle.
    rig.rt.update(|s, tx| {
        s.handle_key_capture(
            &KeyEvent {
                key: Key::Left,
                mods: Mods::default(),
            },
            tx,
        );
    });
    assert_eq!(rig.selected(), Some(order[0]));
    assert_eq!(
        rig.rt.state.preview_full_text.as_deref(),
        Some(expected[&order[0]].as_str())
    );

    // Visit all remaining 17 clips so clip 0 is evicted from the 16-entry LRU cache.
    for &id in &order[1..] {
        rig.press(Key::Right);
        rig.until("clip preview settled", |r| {
            r.selected() == Some(id)
                && r.rt.state.preview_full_text.as_deref() == Some(expected[&id].as_str())
                && r.rt.state.preview_trail.is_some()
        });
    }

    // Jumping back to clip 0 without awaiting worker settle must miss the evicted LRU entry.
    rig.rt.update(|s, tx| {
        s.handle_key_capture(
            &KeyEvent {
                key: Key::Home,
                mods: Mods::default(),
            },
            tx,
        );
    });
    assert_eq!(rig.selected(), Some(order[0]));
    assert!(rig.rt.state.preview_full_text.is_none());

    rig.until("clip 0 preview reloaded", |r| {
        r.rt.state.preview_full_text.as_deref() == Some(expected[&order[0]].as_str())
            && r.rt.state.preview_trail.is_some()
    });

    // Starring invalidates cached preview for the starred clip.
    rig.command('s');
    rig.rt.frame(1.0 / 60.0);
    rig.rt.update(|s, tx| {
        s.handle_key_capture(
            &KeyEvent {
                key: Key::Right,
                mods: Mods::default(),
            },
            tx,
        );
        s.handle_key_capture(
            &KeyEvent {
                key: Key::Left,
                mods: Mods::default(),
            },
            tx,
        );
    });
    assert_eq!(rig.selected(), Some(order[0]));
    assert!(rig.rt.state.preview_full_text.is_none());

    rig.until("clip 0 preview reloaded after star", |r| {
        r.rt.state.preview_full_text.as_deref() == Some(expected[&order[0]].as_str())
    });

    // Deleting removes the clip and never leaves stale deleted preview text on screen.
    let deleted_id = order[0];
    rig.rt.update(|s, tx| {
        s.handle_key_capture(
            &KeyEvent {
                key: Key::Backspace,
                mods: Mods {
                    cmd: true,
                    shift: true,
                    ..Mods::default()
                },
            },
            tx,
        );
    });
    assert_ne!(rig.selected(), Some(deleted_id));
    assert!(!rig.order().contains(&deleted_id));
    assert_ne!(
        rig.rt.state.preview_full_text.as_deref(),
        Some(expected[&deleted_id].as_str())
    );
}

#[test]
fn span_and_card_render_caches_work_across_search_steps() {
    let mut other = Elsewhere::new();
    let n1 = other.copy_text("fn find_needle_one() { let x = \"needle\"; }");
    let _o1 = other.copy_text("fn other_alpha() { let x = \"other\"; }");
    let n2 = other.copy_text("fn find_needle_two() { let y = \"needle\"; }");
    let o2 = other.copy_text("fn other_beta() { let y = \"other\"; }");
    let n3 = other.copy_text("plain line containing needle here");
    let o3 = other.copy_text("plain line containing other here");

    let mut rig = other.open_shelf();
    rig.type_text("needle");
    rig.rt.frame(1.0 / 60.0);
    assert_eq!(rig.order(), [n3, n2, n1]);
    assert_eq!(rig.selected(), Some(n3));

    rig.press(Key::Right);
    assert_eq!(rig.selected(), Some(n2));
    rig.rt.frame(1.0 / 60.0);
    rig.press(Key::Right);
    assert_eq!(rig.selected(), Some(n1));
    rig.press(Key::Left);
    assert_eq!(rig.selected(), Some(n2));
    rig.rt.frame(1.0 / 60.0);

    // Clear "needle" with Escape and switch to "other".
    rig.press(Key::Escape);
    assert!(rig.rt.state.is_open());
    rig.rt.update(|s, tx| {
        s.search_edit = rune::TextEdit::new("other");
        s.search_if_edited(tx);
    });
    rig.rt.frame(1.0 / 60.0);
    assert_eq!(rig.order().len(), 3);
    assert_eq!(rig.selected(), Some(o3));

    rig.press(Key::Right);
    assert_eq!(rig.selected(), Some(o2));
    rig.press(Key::Left);
    assert_eq!(rig.selected(), Some(o3));
    rig.rt.frame(1.0 / 60.0);
}

#[test]
fn prefetch_cache_and_adaptive_paste_handoff_respects_deadline() {
    let (other, [_alpha, bravo, charlie]) = abc();
    let mut rig = other.open_shelf();
    rig.settle();

    // Stepping Right keeps charlie warm in the multi-slot PrefetchCache.
    rig.press(Key::Right);
    assert_eq!(rig.selected(), Some(bravo));
    rig.settle();

    // Zero-hop paste from PrefetchCache after stepping back to charlie.
    rig.rt.update(|s, tx| {
        s.handle_key_capture(
            &KeyEvent {
                key: Key::Left,
                mods: Mods::default(),
            },
            tx,
        );
    });
    assert_eq!(rig.selected(), Some(charlie));
    rig.rt.update(|s, tx| {
        s.handle_key_capture(
            &KeyEvent {
                key: Key::Enter,
                mods: Mods::default(),
            },
            tx,
        );
    });
    assert_eq!(rig.clipboard_text(), "charlie");
    assert!(!rig.rt.state.is_open());
    rig.lose_focus();
    assert_eq!(rig.desk.paste_count(), 1);

    // Hiding clears prefetched payloads.
    rig.toggle();
    rig.settle();
    rig.press(Key::Escape);
    assert!(!rig.rt.state.is_open());
    rig.toggle();
    rig.rt.update(|s, tx| {
        s.handle_key_capture(
            &KeyEvent {
                key: Key::Right,
                mods: Mods::default(),
            },
            tx,
        );
    });
    assert_eq!(rig.selected(), Some(bravo));
    rig.rt.update(|s, tx| {
        s.handle_key_capture(
            &KeyEvent {
                key: Key::Enter,
                mods: Mods::default(),
            },
            tx,
        );
    });
    assert_ne!(rig.clipboard_text(), "bravo");
    assert!(rig.rt.state.is_open());
    rig.press(Key::Escape);
    assert!(!rig.rt.state.is_open());

    // Adaptive paste handoff times out cleanly at 160 ms without sending keys to the wrong app.
    // Reopening immediately (< 60 s) preserves the previous selection (`bravo`), so Enter copies `bravo`.
    rig.toggle();
    rig.settle();
    assert_eq!(rig.selected(), Some(bravo));
    rig.desk.set_frontmost_app(Some(ActiveAppInfo {
        bundle_id: "com.example.other".to_owned(),
        name: "Other".to_owned(),
        pid: EDITOR + 1,
        icon_png: None,
    }));
    rig.press(Key::Enter);
    rig.until("clip copied", |r| r.clipboard_text() == "bravo");
    rig.lose_focus();
    assert_eq!(rig.desk.last_activated_pid(), Some(EDITOR));

    rig.other.clock.advance(100);
    rig.turns(12);
    assert_eq!(rig.desk.paste_count(), 1);
    assert!(!rig.says_paste_yourself());

    rig.other.clock.advance(80);
    rig.until("paste handoff timed out", |r| r.says_paste_yourself());
    assert_eq!(rig.desk.paste_count(), 1);
}

#[test]
#[ignore = "prints phase-2 latency benchmarks; run with --release -- --ignored --nocapture"]
fn phase2_latency_benchmarks() {
    let report = |name: &str, mut samples: Vec<Duration>| {
        samples.sort_unstable();
        let n = samples.len();
        let med = samples[n / 2].as_secs_f64() * 1_000_000.0;
        let p99_idx = ((n * 99).div_ceil(100)).saturating_sub(1).min(n - 1);
        let p99 = samples[p99_idx].as_secs_f64() * 1_000_000.0;
        eprintln!("phase2_bench {name}: median={med:.2}us p99={p99:.2}us (n={n})");
    };

    let mut other = Elsewhere::new();
    let rust_body: String = (0..300)
        .map(|j| {
            format!(
                "pub fn dispatch_item_{j}(value: usize) -> usize {{ value.wrapping_mul({j} + 3) }}\n"
            )
        })
        .collect();
    let json_body: String = (0..360)
        .map(|j| format!("  \"dispatch_field_{j}\": {{\"index\": {j}, \"enabled\": true}},\n"))
        .collect();
    let ts_body: String = (0..320)
        .map(|j| {
            format!("export const dispatchHandler{j} = (input: number): number => input + {j};\n")
        })
        .collect();

    for i in 0..120usize {
        let clip = match i % 6 {
            0 => format!("// clip {i}\n{rust_body}"),
            1 => format!("{{\n  \"id\": {i},\n{json_body}  \"ok\": true\n}}"),
            2 => format!("// ts clip {i}\n{ts_body}"),
            3 => format!(
                "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIiwiaWF0IjoxNzY2NTg2MDAwfQ.sig_{i}"
            ),
            4 => format!(
                "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -10,3 +10,3 @@\n-let old = {i};\n+let dispatch = {i};\n 1766586000"
            ),
            _ => format!("https://example.com/shelf/clip/{i}?ref=dispatch"),
        };
        other.copy_text(&clip);
    }

    let mut rig = other.open_shelf();
    rig.settle();

    // open (30 warm toggle-open + frame iterations)
    rig.press(Key::Escape);
    let mut open_samples = Vec::with_capacity(30);
    for _ in 0..30 {
        rig.settle();
        let t0 = real_time();
        rig.toggle();
        rig.rt.frame(1.0 / 60.0);
        open_samples.push(t0.elapsed());
        rig.press(Key::Escape);
    }
    report("open", open_samples);

    // close (30 Escape hide_panel iterations)
    let mut close_samples = Vec::with_capacity(30);
    for _ in 0..30 {
        rig.toggle();
        rig.settle();
        let t0 = real_time();
        rig.press(Key::Escape);
        close_samples.push(t0.elapsed());
    }
    report("close", close_samples);

    // evict_idle_caches (20 direct iterations)
    let mut evict_samples = Vec::with_capacity(20);
    for _ in 0..20 {
        rig.toggle();
        rig.settle();
        rig.press(Key::Text(" ".to_owned()));
        rig.until("preview loaded before evict", |r| {
            r.rt.state.preview_full_text.is_some()
        });
        rig.press(Key::Escape);
        rig.press(Key::Escape);
        let t0 = real_time();
        rig.rt.state.evict_idle_caches();
        evict_samples.push(t0.elapsed());
    }
    report("evict_idle_caches", evict_samples);

    // step_strip (100 Right/Left + frame iterations with preview closed)
    rig.toggle();
    rig.settle();
    let mut step_strip_samples = Vec::with_capacity(100);
    for i in 0..100 {
        let key = if i % 2 == 0 { Key::Right } else { Key::Left };
        let t0 = real_time();
        rig.press(key);
        step_strip_samples.push(t0.elapsed());
    }
    report("step_strip", step_strip_samples);

    // step_search (100 Right/Left + frame iterations with active search query)
    rig.type_text("dispatch");
    rig.rt.frame(1.0 / 60.0);
    rig.settle();
    let mut step_search_samples = Vec::with_capacity(100);
    for i in 0..100 {
        let key = if i % 2 == 0 { Key::Right } else { Key::Left };
        let t0 = real_time();
        rig.press(key);
        step_search_samples.push(t0.elapsed());
    }
    report("step_search", step_search_samples);
    rig.press(Key::Escape);
    rig.settle();

    // step_preview_warm (prime 16 clips with preview open, then 100 warm steps)
    rig.press(Key::Text(" ".to_owned()));
    rig.until("clip 0 preview loaded", |r| {
        r.rt.state.preview_full_text.is_some() && r.rt.state.preview_trail.is_some()
    });
    let warm_order = rig.order();
    for &id in &warm_order[1..16] {
        rig.press(Key::Right);
        rig.until("warm preview loaded", |r| {
            r.selected() == Some(id)
                && r.rt.state.preview_full_text.is_some()
                && r.rt.state.preview_trail.is_some()
        });
    }
    let mut pos = 15usize;
    let mut dir = -1isize;
    let mut step_preview_samples = Vec::with_capacity(100);
    for _ in 0..100 {
        if pos == 0 {
            dir = 1;
        } else if pos == 15 {
            dir = -1;
        }
        let key = if dir > 0 { Key::Right } else { Key::Left };
        pos = pos.saturating_add_signed(dir);
        let t0 = real_time();
        rig.press(key);
        step_preview_samples.push(t0.elapsed());
    }
    report("step_preview_warm", step_preview_samples);
    rig.press(Key::Escape);
    rig.settle();

    // paste_handoff (20 prefetched Enter -> paste_count increment iterations)
    let mut paste_samples = Vec::with_capacity(20);
    for _ in 0..20 {
        rig.settle();
        let before = rig.desk.paste_count();
        let t0 = real_time();
        rig.rt.update(|s, tx| {
            s.handle_key_capture(
                &KeyEvent {
                    key: Key::Enter,
                    mods: Mods::default(),
                },
                tx,
            );
        });
        rig.lose_focus();
        paste_samples.push(t0.elapsed());
        assert_eq!(rig.desk.paste_count(), before + 1);
        rig.toggle();
    }
    report("paste_handoff", paste_samples);
}

#[test]
fn preview_object_shadow_reveal_chars_and_reply_link_preserve_bytes() {
    let mut rig = Elsewhere::new().start();
    let payload = "echo ok\x1b[201~\u{202E}!";
    rig.desk.simulate_user_copy(
        vec![
            rep(TEXT, payload.as_bytes()),
            rep("public.html", b"<p>echo ok</p>"),
        ],
        None,
    );
    rig.rt.update(|s, _| s.on_clipboard_change());
    rig.until("it is listed", |r| r.rt.state.list.len() == 1);
    let id = rig.rt.state.list.slots()[0].id;
    rig.toggle();
    rig.settle();
    rig.rt.state.list.edit_card(id, |card| {
        card.is_agent = true;
        card.is_remote = true;
        card.machine = Some("Linux box".to_owned());
        card.reply_to_short = Some("7KQ2".to_owned());
        card.attestation_label = Some("reported by Linux box".to_owned());
    });
    rig.rt.state.on_clipboard_id = Some(id);
    rig.press(Key::Text(" ".to_owned()));
    rig.until("full text loaded", |r| {
        r.rt.state.preview_full_text.is_some()
    });
    rig.settle();

    // Object shadow shows live clipboard status, offered formats, and explicit Copy as plain.
    assert!(rig.rt.find("preview-object-shadow").is_some());
    assert!(shows(&rig, "On clipboard"));
    assert!(
        rig.rt
            .elements()
            .iter()
            .any(|el| el.text.as_deref().is_some_and(|t| t.starts_with("Offers ")))
    );
    assert!(rig.rt.find("copy-plain").is_some());

    // Flat reply link slot renders cleanly.
    assert!(rig.rt.find("preview-reply-link").is_some());
    assert!(shows(&rig, "↳ \u{2066}7KQ2\u{2069}"));

    // Hidden/control character caution shows and toggles read-only display without mutating bytes.
    assert!(rig.rt.find("preview-hidden-chars").is_some());
    assert!(!rig.rt.state.reveal_hidden_chars);
    rig.rt.click("toggle-reveal-chars");
    rig.settle();
    assert!(rig.rt.state.reveal_hidden_chars);
    assert!(rig.rt.elements().iter().any(|el| {
        el.text
            .as_deref()
            .is_some_and(|t| t.contains("⟨ESC⟩[201~⟨RLO⟩"))
    }));
    // Stored bytes remain untouched.
    let stored = rig.rt.state.preview_full_text.as_deref().unwrap();
    assert_eq!(stored, payload);
}

#[test]
fn p2_active_waiter_line_and_aggregated_agent_reads_render_without_toasts() {
    use shelf_cli::ipc::ActiveWaiter;

    let mut s = ShelfState::headless_base();
    s.now_ms = 1_766_586_012_000;
    s.agent_reads_1h = 3;
    assert!(s.active_waiter_line().is_none());
    assert!(s.notice.is_none());

    s.active_waiters.push(ActiveWaiter {
        id: 1,
        agent: Some("Codex".to_owned()),
        label: Some("claimed".to_owned()),
        kind_filter: Some("trigger".to_owned()),
        connected_at_ms: 1_766_586_000_000,
    });
    assert_eq!(
        s.active_waiter_line().as_deref(),
        Some("Codex (claimed) waiting")
    );
    s.active_waiters.clear();
    assert!(s.active_waiter_line().is_none());
    assert!(s.notice.is_none());
}

#[test]
fn scroll_back_page_2_with_non_uuidv7_ids_keeps_real_recencies() {
    use shelf_core::ParsedQuery;
    use shelf_protocol::{ClipItem, ContentKind, DeviceId, ItemDetails, ItemId, TextMeta};
    use shelf_store::{MemIndex, SearchOptions};
    use std::sync::{Arc, RwLock};

    let mut idx = MemIndex::default();
    let base_ms = 1_766_586_000_000u64;
    let mut real_ts = std::collections::HashMap::new();
    for i in 0..80u64 {
        let ts = base_ms - i * 60_000;
        let mut raw = [0u8; 16];
        // Random-looking first 48 bits that would read as ~41617mo if treated as UUIDv7.
        let bogus_ts = (0x6239_4500_0000u64 + i * 0x10_000).to_be_bytes();
        raw[0..6].copy_from_slice(&bogus_ts[2..8]);
        raw[6] = 0x40 | (i as u8 & 0x0f);
        raw[7] = i as u8;
        raw[8] = 0x80;
        raw[15] = i as u8;
        let id = ItemId(raw);
        let text = format!("paste migrated clip {i}");
        let item = ClipItem {
            id,
            created_at_ms: ts,
            updated_at_ms: ts,
            origin_device: DeviceId::new("local:mac"),
            kind: ContentKind::Text,
            details: ItemDetails::Text(TextMeta {
                char_count: text.len() as u32,
                word_count: 4,
                line_count: 1,
                token_hint: None,
            }),
            title: None,
            preview_text: text.clone(),
            search_text: text.clone(),
            content_hash: shelf_core::hash_bytes(text.as_bytes()),
            source_app: None,
            source_url: None,
            representations: Vec::new(),
            is_saved: false,
            is_local_only: false,
            deleted_at_ms: None,
        };
        real_ts.insert(id, ts);
        idx.upsert(&item, 1, None, false);
    }

    // Prime exact cache via page 1 (offset 0, full options).
    let q = ParsedQuery::default();
    let p1 = idx.search_with_options(&q, None, 60, 0, SearchOptions::default());
    assert_eq!(p1.ids.len(), 60);

    // Fetch page 2 through the exact-cache fast path (like ShelfState::load_more).
    let p2 = idx.search_with_options(
        &q,
        None,
        60,
        60,
        SearchOptions {
            include_facets: false,
            include_day_histogram: false,
        },
    );
    assert_eq!(p2.ids.len(), 20);
    assert_eq!(p2.recencies_ms.len(), p2.ids.len());

    let mut state = ShelfState::headless_base();
    state.mem_index = Some(Arc::new(RwLock::new(idx)));
    // Feed both pages through build_mem_rows -> ResultList.
    let (rows1, _, _) = state.build_mem_rows(&p1.ids, &p1.recencies_ms, false);
    let (rows2, _, _) = state.build_mem_rows(&p2.ids, &p2.recencies_ms, false);
    state.list.replace(rows1, None);
    state.list.append(rows2, None);

    for slot in state.list.slots() {
        assert_eq!(slot.recency_ms, real_ts[&slot.id]);
    }
    let slots = state.list.slots();
    for pair in slots.windows(2) {
        let gap = crate::theme::format_session_gap(pair[0].recency_ms, pair[1].recency_ms);
        assert!(!gap.contains("41617"), "absurd session gap: {gap}");
    }
}

#[test]
fn stack_placement_rect_handles_caret_edges_and_tiny_display() {
    use crate::state::stack_placement_rect;
    use crate::theme::{CARET_GAP, STACK_HEIGHT, STACK_WIDTH};
    use shelf_platform::{CaretBounds, CaretSource, ShelfBounds};

    let work = ShelfBounds {
        x: 0.0,
        y: 25.0,
        width: 1440.0,
        height: 875.0,
        scale_factor: 2.0,
    };

    // Caret in upper half -> below caret with CARET_GAP.
    let upper = CaretBounds {
        x: 300.0,
        y: 120.0,
        width: 2.0,
        height: 18.0,
        source: CaretSource::SelectedRange,
    };
    assert_eq!(
        stack_placement_rect(work, Some(upper)),
        (300.0, 120.0 + 18.0 + CARET_GAP, STACK_WIDTH, STACK_HEIGHT)
    );

    // Caret near bottom -> flips above caret.
    let bottom = CaretBounds {
        x: 300.0,
        y: 800.0,
        width: 2.0,
        height: 18.0,
        source: CaretSource::SelectedRange,
    };
    assert_eq!(
        stack_placement_rect(work, Some(bottom)),
        (
            300.0,
            800.0 - CARET_GAP - STACK_HEIGHT,
            STACK_WIDTH,
            STACK_HEIGHT
        )
    );

    // Caret near right edge -> clamps X within work area.
    let right = CaretBounds {
        x: 1420.0,
        y: 120.0,
        width: 2.0,
        height: 18.0,
        source: CaretSource::SelectedRange,
    };
    assert_eq!(
        stack_placement_rect(work, Some(right)),
        (
            1440.0 - STACK_WIDTH,
            120.0 + 18.0 + CARET_GAP,
            STACK_WIDTH,
            STACK_HEIGHT
        )
    );

    // Tiny display shorter than STACK_HEIGHT and narrower than STACK_WIDTH -> clamps both.
    let tiny = ShelfBounds {
        x: 0.0,
        y: 0.0,
        width: 320.0,
        height: 400.0,
        scale_factor: 1.0,
    };
    assert_eq!(
        stack_placement_rect(tiny, Some(upper)),
        (0.0, 0.0, 320.0, 400.0)
    );

    // No caret -> centred horizontally, anchored at bottom.
    assert_eq!(
        stack_placement_rect(work, None),
        (
            (1440.0 - STACK_WIDTH) * 0.5,
            25.0 + 875.0 - STACK_HEIGHT,
            STACK_WIDTH,
            STACK_HEIGHT
        )
    );

    // Caret with NaN or off-monitor coordinates falls back to bottom-centre instead of slamming
    // onto the wrong monitor edge or propagating NaN.
    let nan_caret = CaretBounds {
        x: f32::NAN,
        y: 100.0,
        width: 2.0,
        height: 18.0,
        source: CaretSource::SelectedRange,
    };
    assert_eq!(
        stack_placement_rect(work, Some(nan_caret)),
        stack_placement_rect(work, None)
    );
    let other_monitor = CaretBounds {
        x: 2400.0,
        y: 120.0,
        width: 2.0,
        height: 18.0,
        source: CaretSource::SelectedRange,
    };
    assert_eq!(
        stack_placement_rect(work, Some(other_monitor)),
        stack_placement_rect(work, None)
    );

    // Degenerate zero/negative work area stays finite and >= 1 px.
    let degenerate = ShelfBounds {
        x: 0.0,
        y: 0.0,
        width: 0.0,
        height: -10.0,
        scale_factor: 1.0,
    };
    let (dx, dy, dw, dh) = stack_placement_rect(degenerate, None);
    assert!(dx.is_finite() && dy.is_finite() && dw >= 1.0 && dh >= 1.0);
}

#[test]
fn view_mode_persists_across_relaunch() {
    use crate::state::ViewMode;

    assert_eq!(ViewMode::Strip.next(), ViewMode::Stack);
    assert_eq!(ViewMode::Stack.next(), ViewMode::Strip);
    assert_eq!(ViewMode::from_setting("river"), ViewMode::Strip);

    let mut rig = Elsewhere::new().open_shelf();
    assert_eq!(rig.rt.state.view_mode, ViewMode::Strip);
    rig.rt.update(|s, tx| s.cycle_view_mode(tx));
    assert_eq!(rig.rt.state.view_mode, ViewMode::Stack);
    rig.settle();
    let saved: Option<String> = rig.other.store.get_setting("ui.view_mode").unwrap();
    assert_eq!(saved.as_deref(), Some("stack"));

    // A stale StatusUpdated carrying generation 0 must not clobber a newer local view_mode toggle.
    rig.rt.update(|s, tx| {
        s.on_event(
            WorkerEvent::StatusUpdated {
                agent_policy: s.agent_policy.clone(),
                accessibility_granted: s.accessibility_granted,
                login_item_enabled: s.login_item_enabled,
                peers: Vec::new(),
                sync_active: false,
                show_site_icons: s.show_site_icons,
                view_mode: ViewMode::Strip,
                view_mode_gen: 0,
                history_retention: s.history_retention,
                history_retention_gen: 0,
                sense_ocr_enabled: s.sense_ocr_enabled,
                sense_ocr_gen: 0,
                sense_meaning_search: s.sense_meaning_search,
                sense_meaning_gen: 0,
                vectors_indexed: s.vectors_indexed,
                pairing: Vec::new(),
                agent_reads_1h: 0,
                active_waiters: Vec::new(),
            },
            tx,
        );
    });
    assert_eq!(rig.rt.state.view_mode, ViewMode::Stack);

    // Simulate relaunch against the same SQLite store.
    let mut relaunched = rig.other.open_shelf();
    relaunched.settle();
    assert_eq!(relaunched.rt.state.view_mode, ViewMode::Stack);

    // Legacy `"river"` setting gracefully migrates to `Strip` on relaunch.
    relaunched
        .other
        .store
        .set_setting("ui.view_mode", &"river")
        .unwrap();
    let mut migrated = relaunched.other.open_shelf();
    migrated.settle();
    assert_eq!(migrated.rt.state.view_mode, ViewMode::Strip);
}

#[test]
fn reopen_preserves_scroll_within_60s_and_resets_to_newest_after_60s() {
    use std::cell::Cell;
    use std::rc::Rc;

    let mut other = Elsewhere::new();
    for i in 0..30usize {
        other.copy_text(&format!(
            "clip number {i:02} with enough text to overflow strip"
        ));
    }
    let mut rig = other.open_shelf();
    rig.rt.frame(1.0 / 60.0);

    let read_strip_x = |rig: &mut Rig| -> f32 {
        let out = Rc::new(Cell::new(None));
        let sink = Rc::clone(&out);
        rig.rt.update(move |_, tx| {
            tx.read_scroll_offset("strip", move |_: &mut ShelfState, pos, _| {
                sink.set(pos.map(|p| p.offset[0]));
            });
        });
        rig.rt.frame(1.0 / 60.0);
        out.get().expect("strip scroll offset should be readable")
    };

    // Scroll right and move selection away from the newest clip.
    for _ in 0..8 {
        rig.press(Key::Right);
    }
    rig.rt
        .update(|_, tx| tx.scroll_to_instant("strip", 900.0, 0.0));
    rig.rt.frame(1.0 / 60.0);
    let scrolled_x = read_strip_x(&mut rig);
    assert!(
        scrolled_x > 100.0,
        "expected scrolled strip, got {scrolled_x}"
    );
    assert_eq!(rig.rt.state.list.selected_index(), Some(8));

    // Close and wait 15 s (past the 9 s idle cache eviction, still within the 60 s grace window).
    rig.press(Key::Escape);
    assert!(!rig.rt.state.is_open());
    rig.other.clock.advance(15_000);
    rig.turn();
    assert!(rig.rt.state.top_apps.is_empty(), "idle eviction ran at 9 s");

    // Reopen within 60 s -> scroll position and selected clip are preserved, facets restored.
    rig.toggle();
    rig.settle();
    rig.rt.frame(1.0 / 60.0);
    assert_eq!(rig.rt.state.list.selected_index(), Some(8));
    assert!(
        read_strip_x(&mut rig) > 100.0,
        "reopening within 60 s must keep scroll position"
    );
    assert!(!rig.rt.state.top_apps.is_empty());

    // Close and wait 60 s -> reopening resets scroll to 0 and selects the newest clip.
    rig.press(Key::Escape);
    assert!(!rig.rt.state.is_open());
    rig.other.clock.advance(crate::state::REOPEN_RESET_AFTER_MS);
    rig.turn();
    rig.toggle();
    rig.settle();
    rig.rt.frame(1.0 / 60.0);
    assert_eq!(rig.rt.state.list.selected_index(), Some(0));
    assert_eq!(
        read_strip_x(&mut rig),
        0.0,
        "reopening after 60 s must reset strip scroll back to 0"
    );

    // Trackpad-only scroll (selection still on 0, scroll_x > 0) also stays put within 60 s and
    // resets back to 0 after 60 s.
    rig.rt
        .update(|_, tx| tx.scroll_to_instant("strip", 900.0, 0.0));
    rig.rt.frame(1.0 / 60.0);
    assert!(read_strip_x(&mut rig) > 100.0);
    rig.press(Key::Escape);
    rig.other.clock.advance(30_000);
    rig.turn();
    rig.toggle();
    rig.settle();
    rig.rt.frame(1.0 / 60.0);
    assert!(
        read_strip_x(&mut rig) > 100.0,
        "trackpad scroll must stay preserved within 60 s"
    );

    rig.press(Key::Escape);
    rig.other.clock.advance(crate::state::REOPEN_RESET_AFTER_MS);
    rig.turn();
    rig.toggle();
    rig.settle();
    rig.rt.frame(1.0 / 60.0);
    assert_eq!(
        read_strip_x(&mut rig),
        0.0,
        "trackpad scroll must reset to 0 after 60 s"
    );
}

#[test]
fn idle_eviction_keeps_visible_card_cache_and_urgent_trim_clears_it() {
    let mut other = Elsewhere::new();
    let mut ids = Vec::new();
    for i in 0..20usize {
        ids.push(other.copy_text(&format!("card-{i:02} content for cache retention")));
    }
    let mut rig = other.open_shelf();
    // Newest clip is index 0.
    let newest = *ids.last().unwrap();
    assert!(rig.rt.state.card_cache_contains(newest));
    assert!(rig.rt.state.card_cache_len() > 0);

    // Hide and trigger 9 s idle eviction: first-screen card metadata stays warm.
    rig.press(Key::Escape);
    assert!(!rig.rt.state.is_open());
    rig.rt.state.evict_idle_caches();
    assert!(
        rig.rt.state.card_cache_contains(newest),
        "first-screen card_cache entry must survive 9 s idle eviction"
    );

    // Urgent memory pressure clears card_cache completely.
    rig.rt.state.trim_memory(true);
    assert_eq!(
        rig.rt.state.card_cache_len(),
        0,
        "urgent trim_memory(true) must clear card_cache"
    );
}

#[test]
fn open_defers_status_refresh_until_first_settled_draw() {
    let (other, _) = abc();
    let mut rig = other.start();
    assert!(!rig.rt.state.pending_status_refresh());

    rig.toggle();
    assert!(rig.rt.state.is_open());
    assert!(
        rig.rt.state.pending_status_refresh(),
        "show_shelf must defer RefreshStatus until after Wait::Open settles"
    );

    rig.settle();
    rig.rt.state.on_drawn();
    assert!(
        !rig.rt.state.pending_status_refresh(),
        "on_drawn must flush deferred RefreshStatus once visible pictures settle"
    );
}

#[test]
fn repeated_escape_does_not_step_back_or_close() {
    let (other, _) = abc();
    let mut rig = other.open_shelf();
    rig.press(Key::Text(" ".to_owned()));
    assert!(rig.rt.state.preview_open);

    // Held Escape repeat must be ignored and leave preview and panel open.
    rig.rt.repeat_key(Key::Escape.into());
    rig.turn();
    assert!(rig.rt.state.preview_open);
    assert!(rig.rt.state.is_open());

    // Real Escape press closes preview, and a repeat must not immediately close the panel.
    rig.press(Key::Escape);
    assert!(!rig.rt.state.preview_open);
    assert!(rig.rt.state.is_open());

    rig.rt.repeat_key(Key::Escape.into());
    rig.turn();
    assert!(rig.rt.state.is_open());
}

fn card_for_test(other: &Elsewhere, id: ItemId) -> crate::model::CardItem {
    let item = other.item(id);
    let mut hl = rune_highlights::Highlighter::new();
    crate::model::CardItem::from_clip(&item, None, &mut hl)
}

#[test]
fn meaning_results_stay_below_exact_hits_without_jumping_selection_and_deduplicate() {
    let mut other = Elsewhere::new();
    let alpha = other.copy_text("quarterly invoice summary");
    let bravo = other.copy_text("monthly receipt ledger");
    let charlie = other.copy_text("quarterly invoice receipt");
    let mut rig = other.open_shelf();

    rig.rt.state.search_edit = rune::TextEdit::new("quarterly");
    rig.rt.update(|s, tx| s.search_if_edited(tx));
    rig.settle();

    let exact_order = rig.order();
    assert_eq!(exact_order, vec![charlie, alpha]);
    assert_eq!(rig.selected(), Some(charlie));
    let meaning_gen = rig.rt.state.meaning_gen;

    // Include duplicate exact hit `alpha` plus unique meaning hit `bravo`.
    let alpha_card = card_for_test(&rig.other, alpha);
    let bravo_card = card_for_test(&rig.other, bravo);
    rig.rt.update(|s, tx| {
        s.on_event(
            WorkerEvent::MeaningResults {
                generation: meaning_gen,
                cards: vec![alpha_card, bravo_card],
            },
            tx,
        );
    });

    assert_eq!(
        rig.order(),
        vec![charlie, alpha, bravo],
        "exact hits stay first and duplicates are removed"
    );
    assert_eq!(
        rig.rt.state.list.meaning_divider(),
        Some(2),
        "divider sits immediately after exact hits"
    );
    assert_eq!(
        rig.selected(),
        Some(charlie),
        "selection must never jump when meaning hits arrive below exact matches"
    );
    assert_eq!(rig.rt.state.meaning_hits.len(), 1);
    assert_eq!(rig.rt.state.meaning_hits[0].id, bravo);

    // Arrow navigation reaches the meaning hit seamlessly.
    rig.press(Key::Right);
    assert_eq!(rig.selected(), Some(alpha));
    rig.press(Key::Right);
    assert_eq!(rig.selected(), Some(bravo));
}

#[test]
fn stale_meaning_results_are_discarded() {
    let mut other = Elsewhere::new();
    let alpha = other.copy_text("billing receipt archive");
    let mut rig = other.open_shelf();

    rig.rt.state.search_edit = rune::TextEdit::new("unmatched");
    rig.rt.update(|s, tx| s.search_if_edited(tx));
    rig.settle();
    let stale_gen = rig.rt.state.meaning_gen;

    // User edits the search query again, invalidating `stale_gen`.
    rig.rt.state.search_edit = rune::TextEdit::new("still unmatched");
    rig.rt.update(|s, tx| s.search_if_edited(tx));
    rig.settle();
    assert!(rig.rt.state.meaning_gen > stale_gen);

    let card = card_for_test(&rig.other, alpha);
    let mut changed = false;
    rig.rt.update(|s, tx| {
        changed = s.on_event(
            WorkerEvent::MeaningResults {
                generation: stale_gen,
                cards: vec![card],
            },
            tx,
        );
    });
    assert!(!changed, "stale generation must be ignored");
    assert!(rig.order().is_empty());
    assert!(rig.rt.state.meaning_hits.is_empty());
    assert_eq!(rig.rt.state.list.meaning_divider(), None);
}

#[test]
fn meaning_results_with_no_exact_hits_select_first_and_copy_auto_closes() {
    let mut other = Elsewhere::new();
    let receipt = other.copy_text("hotel booking confirmation");
    let mut rig = other.open_shelf();

    rig.rt.state.search_edit = rune::TextEdit::new("lodging");
    rig.rt.update(|s, tx| s.search_if_edited(tx));
    rig.settle();
    assert!(rig.order().is_empty());
    assert_eq!(rig.selected(), None);

    let meaning_gen = rig.rt.state.meaning_gen;
    let card = card_for_test(&rig.other, receipt);
    rig.rt.update(|s, tx| {
        s.on_event(
            WorkerEvent::MeaningResults {
                generation: meaning_gen,
                cards: vec![card],
            },
            tx,
        );
    });

    assert_eq!(rig.order(), vec![receipt]);
    assert_eq!(rig.rt.state.list.meaning_divider(), Some(0));
    assert_eq!(
        rig.selected(),
        Some(receipt),
        "first meaning hit is selected when exact results are empty"
    );

    // ⌘C copies the meaning hit and auto-closes Shelf.
    rig.command('c');
    rig.until("meaning hit copied", |r| {
        r.clipboard_text() == "hotel booking confirmation"
    });
    assert!(
        !rig.rt.state.is_open(),
        "copying a meaning hit closes Shelf"
    );
    assert_eq!(rig.desk.paste_count(), 0);
}

#[test]
fn miss_audition_logs_only_old_recopy_within_ten_minutes() {
    let mut other = Elsewhere::new();
    let old_clip = other.copy_text("original database credentials guide");
    let old_created_at = other.item(old_clip).created_at_ms;
    let mut rig = other.open_shelf();

    // 1. User searches "postgres setup", closes without picking, then copies a BRAND-NEW clip.
    rig.rt.state.search_edit = rune::TextEdit::new("postgres setup");
    rig.rt.update(|s, tx| s.search_if_edited(tx));
    rig.settle();
    rig.toggle(); // Close without picking.
    rig.settle();
    rig.other.clock.advance(5_000);
    let new_clip = rig.other.copy_text("freshly written note");
    let new_created_at = rig.other.item(new_clip).created_at_ms;
    rig.rt.update(|s, tx| {
        s.on_event(
            WorkerEvent::ClipCaptured {
                id: new_clip,
                created_at_ms: new_created_at,
            },
            tx,
        );
    });
    rig.settle();
    assert!(
        rig.other.store.list_search_misses(10).unwrap().is_empty(),
        "brand-new clip copied after closing must not record a search_miss"
    );

    // 2. Re-copying the older clip within 10 min DOES record a search_miss.
    rig.other.clock.advance(30_000);
    rig.rt.update(|s, tx| {
        s.on_event(
            WorkerEvent::ClipCaptured {
                id: old_clip,
                created_at_ms: old_created_at,
            },
            tx,
        );
    });
    rig.settle();
    let misses = rig.other.store.list_search_misses(10).unwrap();
    assert_eq!(misses.len(), 1);
    assert_eq!(misses[0].query, "postgres setup");
    assert_eq!(misses[0].item_id, old_clip);

    // 3. After > 10 min, an abandoned search expires and does NOT log a miss.
    rig.toggle();
    rig.settle();
    rig.rt.state.search_edit = rune::TextEdit::new("expired query");
    rig.rt.update(|s, tx| s.search_if_edited(tx));
    rig.settle();
    rig.toggle(); // Close without picking.
    rig.settle();
    rig.other.clock.advance(11 * 60 * 1_000);
    rig.rt.update(|s, tx| {
        s.on_event(
            WorkerEvent::ClipCaptured {
                id: old_clip,
                created_at_ms: old_created_at,
            },
            tx,
        );
    });
    rig.settle();
    assert_eq!(
        rig.other.store.list_search_misses(10).unwrap().len(),
        1,
        "re-copy after > 10 minutes must not log a search_miss"
    );

    // 4. Closing after picking (copy/paste) does NOT record a failed search.
    rig.toggle();
    rig.settle();
    rig.rt.state.search_edit = rune::TextEdit::new("database");
    rig.rt.update(|s, tx| s.search_if_edited(tx));
    rig.settle();
    rig.command('c');
    rig.until("picked clip copied", |r| !r.rt.state.is_open());
    rig.other.clock.advance(5_000);
    rig.rt.update(|s, tx| {
        s.on_event(
            WorkerEvent::ClipCaptured {
                id: old_clip,
                created_at_ms: old_created_at,
            },
            tx,
        );
    });
    rig.settle();
    assert_eq!(
        rig.other.store.list_search_misses(10).unwrap().len(),
        1,
        "picking a clip clears failed-search tracking"
    );
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "integration test owns and joins its mock sense.sock server thread"
)]
fn worker_meaning_search_queries_sense_sock_and_hydrates_ranked_cards() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;

    let mut other = Elsewhere::new();
    let doc_exact = other.copy_text("exact invoice");
    let doc_semantic = other.copy_text("travel lodging receipt");
    let pending = other
        .store
        .list_unindexed_vectors("mock-sense", "v1", 64, None, 10)
        .unwrap();
    for clip in pending {
        let mut vec = vec![0.0f32; 64];
        if clip.item_id == doc_semantic {
            vec[0] = 1.0;
        } else {
            vec[1] = 1.0;
        }
        let (scale, bytes) = shelf_store::quantise_int8(&vec, 64).unwrap();
        other
            .store
            .set_item_vector(
                clip.item_id,
                &clip.text_hash,
                "mock-sense",
                "v1",
                64,
                scale,
                &bytes,
                other.clock.now_unix_ms(),
            )
            .unwrap();
    }

    let sock_path = other
        .dir
        .path()
        .join(crate::sense_client::SENSE_SOCKET_FILENAME);
    let listener = UnixListener::bind(&sock_path).unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut line = String::new();
        BufReader::new(stream.try_clone().unwrap())
            .read_line(&mut line)
            .unwrap();
        let req: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(req["op"], "embed_query");
        assert_eq!(req["query"], "hotel bill");
        let mut vec = vec![0.0f32; 64];
        vec[0] = 1.0;
        let resp = serde_json::json!({
            "ok": true,
            "model_name": "mock-sense",
            "model_version": "v1",
            "dim": 64,
            "vec": vec,
        });
        writeln!(stream, "{resp}").unwrap();
        stream.flush().unwrap();
    });

    let mut rig = other.open_shelf();
    rig.rt.state.search_edit = rune::TextEdit::new("exact invoice");
    rig.rt.update(|s, tx| s.search_if_edited(tx));
    rig.settle();
    assert_eq!(rig.order(), vec![doc_exact]);

    let meaning_gen = rig.rt.state.meaning_gen;
    rig.rt
        .state
        .worker
        .as_ref()
        .unwrap()
        .send(WorkerCommand::MeaningSearch {
            generation: meaning_gen,
            query: "hotel bill".to_owned(),
            filter: Box::new(shelf_core::ParsedQuery::default()),
            exclude: vec![doc_exact],
            limit: 8,
        });
    rig.until("meaning results arrive from sense.sock", |r| {
        !r.rt.state.meaning_hits.is_empty()
    });
    assert_eq!(rig.rt.state.meaning_hits.len(), 1);
    assert_eq!(rig.rt.state.meaning_hits[0].id, doc_semantic);
    assert_eq!(rig.order(), vec![doc_exact, doc_semantic]);
    assert_eq!(rig.rt.state.list.meaning_divider(), Some(1));
    assert_eq!(rig.selected(), Some(doc_exact));
    server.join().unwrap();
}

#[test]
fn history_retention_confirms_cancels_and_erases_locally_only() {
    use shelf_store::HistoryRetention;

    const DAY_MS: u64 = 86_400_000;
    let mut other = Elsewhere::new();
    let now = other.clock.now_unix_ms();

    // Two old unsaved clips, one old starred clip, and one recent clip.
    other.clock.set(now - 45 * DAY_MS);
    let old_a = other.copy_text("old unsaved alpha");
    let old_b = other.copy_text("old unsaved bravo");
    let old_starred = other.copy_text("old starred keep");
    other
        .store
        .set_saved(old_starred, true, other.clock.as_ref())
        .unwrap();
    other.clock.set(now - 2 * DAY_MS);
    let recent = other.copy_text("recent clip keep");
    other.clock.set(now);

    let sync_ops_before = other.store.sync_ops_for_peer_since(0, None, 100).unwrap();
    let tombstones_before = sync_ops_before
        .iter()
        .filter(|(_, op)| matches!(op.kind, shelf_protocol::SyncOpKind::TombstoneItem { .. }))
        .count();
    assert_eq!(tombstones_before, 0);

    let mut rig = other.open_shelf();
    rig.command(',');
    rig.settle();
    rig.rt
        .update(|s, tx| s.set_settings_page(crate::state::SettingsPage::History, tx));
    rig.settle();
    assert_eq!(rig.rt.state.history_retention, HistoryRetention::Forever);
    assert_eq!(rig.rt.state.pending_retention_confirm, None);

    // Selecting 1 month triggers inline confirmation for exactly the 2 old unsaved clips.
    rig.rt
        .update(|s, tx| s.request_history_retention(HistoryRetention::Month, tx));
    rig.until("retention preview arrives", |r| {
        r.rt.state.pending_retention_confirm.is_some()
    });
    assert_eq!(
        rig.rt.state.pending_retention_confirm,
        Some((HistoryRetention::Month, 2))
    );
    assert_eq!(rig.rt.state.history_retention, HistoryRetention::Forever);
    assert!(rig.other.is_listed(old_a));
    assert!(rig.other.is_listed(old_b));
    assert!(rig.other.is_listed(old_starred));
    assert!(rig.other.is_listed(recent));

    // Inline confirmation bar renders cleanly and passes accessibility audit.
    rig.turns(3);
    assert!(rig.rt.find("retention-confirm").is_some());
    assert!(rig.rt.find("retention-erase").is_some());
    assert!(rig.rt.find("retention-cancel").is_some());
    assert!(
        rig.rt.a11y_audit().is_empty(),
        "strip settings confirm a11y audit: {:?}",
        rig.rt.a11y_audit()
    );

    // Cancel clears confirmation and leaves all 4 clips intact.
    rig.rt.update(|s, tx| s.cancel_history_retention(tx));
    rig.settle();
    assert_eq!(rig.rt.state.pending_retention_confirm, None);
    assert_eq!(rig.rt.state.history_retention, HistoryRetention::Forever);
    assert!(rig.other.is_listed(old_a));
    assert!(rig.other.is_listed(old_b));
    assert!(rig.other.is_listed(old_starred));
    assert!(rig.other.is_listed(recent));

    // Closing Settings also clears any pending confirmation without erasing.
    rig.rt
        .update(|s, tx| s.request_history_retention(HistoryRetention::Month, tx));
    rig.until("retention preview arrives again", |r| {
        r.rt.state.pending_retention_confirm.is_some()
    });
    rig.rt.update(|s, tx| s.toggle_settings(tx));
    assert_eq!(rig.rt.state.pending_retention_confirm, None);

    // Re-open Settings, pick 1 month, and confirm Erase.
    rig.command(',');
    rig.settle();
    rig.rt
        .update(|s, tx| s.set_settings_page(crate::state::SettingsPage::History, tx));
    rig.settle();
    rig.rt
        .update(|s, tx| s.request_history_retention(HistoryRetention::Month, tx));
    rig.until("retention preview ready to confirm", |r| {
        r.rt.state.pending_retention_confirm == Some((HistoryRetention::Month, 2))
    });
    rig.rt.update(|s, tx| s.confirm_history_retention(tx));
    rig.settle();

    assert_eq!(rig.rt.state.history_retention, HistoryRetention::Month);
    assert_eq!(rig.rt.state.pending_retention_confirm, None);
    assert_eq!(
        rig.other.store.load_history_retention().unwrap(),
        HistoryRetention::Month
    );
    assert_eq!(
        rig.other
            .store
            .get_setting::<String>(shelf_store::SETTING_HISTORY_RETENTION)
            .unwrap()
            .as_deref(),
        Some("1m")
    );
    assert!(rig.other.store.get_item(old_a).unwrap().is_none());
    assert!(rig.other.store.get_item(old_b).unwrap().is_none());
    assert!(rig.other.is_listed(old_starred));
    assert!(rig.other.is_listed(recent));

    // Local-only retention pruning emits zero TombstoneItem sync ops.
    let sync_ops_after = rig
        .other
        .store
        .sync_ops_for_peer_since(0, None, 100)
        .unwrap();
    let tombstones_after = sync_ops_after
        .iter()
        .filter(|(_, op)| matches!(op.kind, shelf_protocol::SyncOpKind::TombstoneItem { .. }))
        .count();
    assert_eq!(tombstones_after, 0);
}

#[test]
fn retention_cancel_and_close_ignore_stale_previews_and_allow_status_updates() {
    use shelf_store::HistoryRetention;

    const DAY_MS: u64 = 86_400_000;
    let mut other = Elsewhere::new();
    let now = other.clock.now_unix_ms();
    other.clock.set(now - 20 * DAY_MS);
    let old = other.copy_text("twenty day old clip");
    other.clock.set(now);

    let mut rig = other.open_shelf();
    rig.command(',');
    rig.settle();
    assert_eq!(rig.rt.state.history_retention, HistoryRetention::Forever);

    // Select 1 week, then immediately click back to Forever before preview reply arrives.
    rig.rt
        .update(|s, tx| s.request_history_retention(HistoryRetention::Week, tx));
    rig.rt
        .update(|s, tx| s.request_history_retention(HistoryRetention::Forever, tx));
    rig.settle();
    assert_eq!(rig.rt.state.history_retention, HistoryRetention::Forever);
    assert_eq!(rig.rt.state.pending_retention_confirm, None);
    assert!(rig.other.is_listed(old));
    assert_eq!(
        rig.other.store.load_history_retention().unwrap(),
        HistoryRetention::Forever
    );

    // Legitimate StatusUpdated must still update history_retention after cancelling a preview.
    rig.rt.update(|s, tx| {
        s.on_event(
            WorkerEvent::StatusUpdated {
                agent_policy: shelf_core::AgentPolicy::default(),
                accessibility_granted: true,
                login_item_enabled: false,
                peers: Vec::new(),
                sync_active: false,
                show_site_icons: true,
                view_mode: crate::state::ViewMode::Strip,
                view_mode_gen: 0,
                history_retention: HistoryRetention::SixMonths,
                history_retention_gen: 0,
                sense_ocr_enabled: true,
                sense_ocr_gen: 0,
                sense_meaning_search: true,
                sense_meaning_gen: 0,
                vectors_indexed: 0,
                pairing: Vec::new(),
                agent_reads_1h: 0,
                active_waiters: Vec::new(),
            },
            tx,
        );
    });
    assert_eq!(rig.rt.state.history_retention, HistoryRetention::SixMonths);

    // Selecting 1 week and closing Settings before preview reply also ignores the preview.
    rig.rt
        .update(|s, tx| s.request_history_retention(HistoryRetention::Week, tx));
    rig.rt.update(|s, tx| s.toggle_settings(tx));
    rig.settle();
    assert!(!rig.rt.state.settings_open);
    assert_eq!(rig.rt.state.pending_retention_confirm, None);
    assert_eq!(
        rig.other.store.load_history_retention().unwrap(),
        HistoryRetention::Forever
    );
    assert!(rig.other.is_listed(old));
}

#[test]
fn settings_retention_confirm_and_clear_vectors_audit_clean_at_strip_and_stack_width() {
    use crate::theme::{STACK_HEIGHT, STACK_WIDTH};
    use shelf_store::{HistoryRetention, embed_input_for_item, embed_text_hash, quantise_int8};

    const DAY_MS: u64 = 86_400_000;
    let mut other = Elsewhere::new();
    let now = other.clock.now_unix_ms();
    other.clock.set(now - 45 * DAY_MS);
    let old = other.copy_text("old clip for stack confirm audit");
    other.clock.set(now);
    let vec = {
        let mut v = vec![0.0f32; 64];
        v[0] = 1.0;
        v
    };
    let (scale, bytes) = quantise_int8(&vec, 64).unwrap();
    let item = other.item(old);
    let hash = embed_text_hash(&embed_input_for_item(
        item.title.as_deref(),
        &item.search_text,
    ));
    other
        .store
        .set_item_vector(old, &hash, "mock-sense", "v1", 64, scale, &bytes, now)
        .unwrap();

    // Strip width check.
    let desk = FakePlatform::new();
    let (worker, fake, clock) = (other.worker(), desk.clone(), other.clock.clone());
    let rt = crate::turns::report_slow_ones(crate::app(crate::spec()))
        .init(move || {
            let mut state = ShelfState::headless_base();
            state.panel = Panel::Closed;
            state.desktop = Desktop::fake(&fake);
            state.clock = clock;
            state.start_capture(Box::new(fake), &worker);
            state.worker = Some(worker);
            state.start_search();
            state
        })
        .headless_runtime((STACK_WIDTH, STACK_HEIGHT), Env::default());
    let mut rig = Rig { rt, desk, other };
    rig.settle();
    rig.toggle();
    rig.settle();
    rig.rt
        .update(|s, tx| s.set_view_mode(crate::state::ViewMode::Stack, tx));
    rig.command(',');
    rig.settle();
    rig.rt
        .update(|s, tx| s.set_settings_page(crate::state::SettingsPage::History, tx));
    rig.settle();
    rig.rt
        .update(|s, tx| s.request_history_retention(HistoryRetention::Month, tx));
    rig.until("stack retention preview arrives", |r| {
        r.rt.state.pending_retention_confirm == Some((HistoryRetention::Month, 1))
    });
    rig.turns(3);

    assert!(rig.rt.find("retention-confirm").is_some());
    assert!(rig.rt.find("clear-vectors").is_some());
    let issues = rig.rt.a11y_audit();
    assert!(issues.is_empty(), "stack settings a11y audit: {issues:?}");

    for (role, label) in [
        ("radio", "Keep history for 1 week"),
        ("radio", "Keep history for 1 month"),
        ("radio", "Keep history for 6 months"),
        ("radio", "Keep history for 1 year"),
        ("radio", "Keep history for Forever"),
        ("button", "Cancel"),
        ("button", "Erase"),
        ("button", "Clear search index"),
    ] {
        let node = rig
            .rt
            .find_by_role(role, label)
            .unwrap_or_else(|e| panic!("missing {role} {label:?}: {e:?}"));
        assert!(
            node.rect[0] >= 0.0 && node.rect[0] + node.rect[2] <= STACK_WIDTH + 0.5,
            "{label} overflows {STACK_WIDTH}px stack width: {:?}",
            node.rect
        );
    }
}

#[test]
fn store_mutated_clears_stale_meaning_hits_and_reschedules_search() {
    let mut other = Elsewhere::new();
    let doc_exact = other.copy_text("exact invoice alpha");
    let doc_semantic = other.copy_text("lodging receipt beta");
    let mut rig = other.open_shelf();

    let card = (**rig
        .rt
        .state
        .list
        .card(doc_semantic)
        .expect("semantic card loaded"))
    .clone();
    rig.rt.state.search_edit = rune::TextEdit::new("exact");
    rig.rt.update(|s, tx| s.search_if_edited(tx));
    rig.settle();
    assert_eq!(rig.order(), vec![doc_exact]);

    let gen_before = rig.rt.state.meaning_gen;
    rig.rt.update(|s, tx| {
        s.on_event(
            WorkerEvent::MeaningResults {
                generation: gen_before,
                cards: vec![card],
            },
            tx,
        );
    });
    assert_eq!(rig.rt.state.meaning_hits.len(), 1);
    assert_eq!(rig.order(), vec![doc_exact, doc_semantic]);

    let mut redraw = false;
    rig.rt.update(|s, tx| {
        redraw = s.on_event(WorkerEvent::StoreMutated, tx);
    });
    assert!(redraw);
    assert!(rig.rt.state.meaning_gen > gen_before);
    assert!(rig.rt.state.meaning_hits.is_empty());
    assert_eq!(rig.rt.state.list.meaning_divider(), None);
    assert_eq!(rig.order(), vec![doc_exact]);
}

#[test]
fn sense_meaning_toggle_and_clear_vectors_persist_and_gate_search() {
    use shelf_store::{embed_input_for_item, embed_text_hash, quantise_int8};

    let mut other = Elsewhere::new();
    let doc_exact = other.copy_text("exact match alpha");
    let doc_semantic = other.copy_text("lodging invoice summary");

    let mut vec = vec![0.0f32; 64];
    vec[0] = 1.0;
    let (scale, bytes) = quantise_int8(&vec, 64).unwrap();
    let item = other.item(doc_semantic);
    let input = embed_input_for_item(item.title.as_deref(), &item.search_text);
    let hash = embed_text_hash(&input);
    other
        .store
        .set_item_vector(
            doc_semantic,
            &hash,
            "mock-sense",
            "v1",
            64,
            scale,
            &bytes,
            other.clock.now_unix_ms(),
        )
        .unwrap();
    assert_eq!(other.store.vector_revision().unwrap().0, 1);

    let mut rig = other.open_shelf();
    rig.command(',');
    rig.settle();
    rig.rt
        .update(|s, tx| s.set_settings_page(crate::state::SettingsPage::History, tx));
    rig.settle();
    assert!(rig.rt.state.sense_meaning_search);
    assert_eq!(rig.rt.state.vectors_indexed, 1);
    assert!(rig.rt.find("clear-vectors").is_some());

    // Filter to doc_exact so doc_semantic is not already an exact match when appended as a
    // meaning hit, then toggle Search by meaning OFF.
    let card = (**rig
        .rt
        .state
        .list
        .card(doc_semantic)
        .expect("semantic card loaded"))
    .clone();
    rig.rt.state.search_edit = rune::TextEdit::new("exact");
    rig.rt.update(|s, tx| s.search_if_edited(tx));
    rig.settle();
    assert_eq!(rig.order(), vec![doc_exact]);

    let meaning_gen = rig.rt.state.meaning_gen;
    rig.rt.update(|s, tx| {
        s.on_event(
            WorkerEvent::MeaningResults {
                generation: meaning_gen,
                cards: vec![card],
            },
            tx,
        );
    });
    assert_eq!(rig.rt.state.meaning_hits.len(), 1);
    assert_eq!(rig.order(), vec![doc_exact, doc_semantic]);

    rig.rt.update(|s, tx| s.toggle_sense_meaning_search(tx));
    rig.settle();
    assert!(!rig.rt.state.sense_meaning_search);
    assert!(rig.rt.state.meaning_hits.is_empty());

    // Typing a query while meaning search is OFF must not arm a pending MeaningSearch query.
    rig.rt.state.search_edit = rune::TextEdit::new("lodging receipt");
    rig.rt.update(|s, tx| s.search_if_edited(tx));
    rig.settle();
    assert!(rig.rt.state.meaning_hits.is_empty());

    // Even a direct MeaningSearch command must be ignored while meaning search is OFF.
    let meaning_gen_off = rig.rt.state.meaning_gen;
    rig.rt
        .state
        .worker
        .as_ref()
        .unwrap()
        .send(WorkerCommand::MeaningSearch {
            generation: meaning_gen_off,
            query: "lodging invoice".to_owned(),
            filter: Box::new(shelf_core::ParsedQuery::default()),
            exclude: vec![doc_exact],
            limit: 8,
        });
    rig.settle();
    assert!(rig.rt.state.meaning_hits.is_empty());

    // Verify exact item IDs stay visible and setting persists across relaunch.
    let saved: Option<bool> = rig.other.store.get_setting("sense_meaning_search").unwrap();
    assert_eq!(saved, Some(false));
    let mut relaunched = rig.other.open_shelf();
    relaunched.settle();
    assert!(!relaunched.rt.state.sense_meaning_search);
    assert_eq!(relaunched.rt.state.vectors_indexed, 1);

    // Clearing vector cache deletes rows and resets vectors_indexed to 0.
    relaunched.rt.update(|s, tx| s.clear_vector_index(tx));
    relaunched.settle();
    assert_eq!(relaunched.rt.state.vectors_indexed, 0);
    assert_eq!(relaunched.other.store.vector_revision().unwrap().0, 0);
    assert!(relaunched.order().contains(&doc_exact));
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "integration test owns and joins its mock sense.sock server thread"
)]
fn worker_meaning_search_respects_active_filters_and_skips_deleted_without_starving() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;

    let mut other = Elsewhere::new();
    let doc_deleted = other.copy_text("deleted lodging receipt");
    let _doc_unsaved = other.copy_text("unsaved lodging receipt");
    let doc_saved = other.copy_text("saved lodging receipt");
    other
        .store
        .set_saved(doc_saved, true, other.clock.as_ref())
        .unwrap();

    // Give deleted + unsaved HIGHER cosine scores than saved so pre-filter truncation would starve saved.
    let pending = other
        .store
        .list_unindexed_vectors("mock-sense", "v1", 64, None, 10)
        .unwrap();
    for clip in pending {
        let mut vec = vec![0.0f32; 64];
        vec[0] = 1.0;
        if clip.item_id == doc_saved {
            vec[1] = 0.25;
        }
        let (scale, bytes) = shelf_store::quantise_int8(&vec, 64).unwrap();
        other
            .store
            .set_item_vector(
                clip.item_id,
                &clip.text_hash,
                "mock-sense",
                "v1",
                64,
                scale,
                &bytes,
                other.clock.now_unix_ms(),
            )
            .unwrap();
    }
    other
        .store
        .hide_item(doc_deleted, other.clock.as_ref())
        .unwrap();

    let sock_path = other
        .dir
        .path()
        .join(crate::sense_client::SENSE_SOCKET_FILENAME);
    let listener = UnixListener::bind(&sock_path).unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut line = String::new();
        BufReader::new(stream.try_clone().unwrap())
            .read_line(&mut line)
            .unwrap();
        let mut vec = vec![0.0f32; 64];
        vec[0] = 1.0;
        let resp = serde_json::json!({
            "ok": true,
            "model_name": "mock-sense",
            "model_version": "v1",
            "dim": 64,
            "vec": vec,
        });
        writeln!(stream, "{resp}").unwrap();
        stream.flush().unwrap();
    });

    let mut rig = other.open_shelf();
    rig.rt.state.search_edit = rune::TextEdit::new("unmatched");
    rig.rt.update(|s, tx| {
        s.dispatch_filter(
            crate::filters::FilterEvent::SetKind(crate::model::FilterTab::Saved),
            tx,
        );
        s.search_if_edited(tx);
    });
    rig.settle();
    assert!(rig.order().is_empty());

    let meaning_gen = rig.rt.state.meaning_gen;
    let filter = shelf_core::ParsedQuery {
        saved_only: true,
        ..Default::default()
    };
    rig.rt
        .state
        .worker
        .as_ref()
        .unwrap()
        .send(WorkerCommand::MeaningSearch {
            generation: meaning_gen,
            query: "hotel bill".to_owned(),
            filter: Box::new(filter),
            exclude: Vec::new(),
            limit: 1,
        });
    rig.until("filtered meaning result arrives", |r| {
        !r.rt.state.meaning_hits.is_empty()
    });
    assert_eq!(rig.rt.state.meaning_hits.len(), 1);
    assert_eq!(rig.rt.state.meaning_hits[0].id, doc_saved);
    assert_eq!(rig.order(), vec![doc_saved]);
    server.join().unwrap();
}

#[test]
fn miss_audition_skips_esc_cleared_exact_hits_and_secret_queries() {
    let mut other = Elsewhere::new();
    let old_clip = other.copy_text("original database credentials guide");
    let old_created_at = other.item(old_clip).created_at_ms;
    let mut rig = other.open_shelf();

    // 1. Query cleared via Esc before close must NOT arm last_failed_search.
    rig.rt.state.search_edit = rune::TextEdit::new("nonexistent needle");
    rig.rt.update(|s, tx| s.search_if_edited(tx));
    rig.settle();
    rig.press(Key::Escape); // clears search text
    rig.settle();
    rig.press(Key::Escape); // closes panel with empty search box
    rig.settle();
    rig.other.clock.advance(5_000);
    rig.rt.update(|s, tx| {
        s.on_event(
            WorkerEvent::ClipCaptured {
                id: old_clip,
                created_at_ms: old_created_at,
            },
            tx,
        );
    });
    rig.settle();
    assert!(
        rig.other.store.list_search_misses(10).unwrap().is_empty(),
        "query cleared with Esc must not log a search_miss"
    );

    // 2. Non-zero exact hits must NOT log a search_miss even if closed without picking.
    rig.toggle();
    rig.settle();
    rig.rt.state.search_edit = rune::TextEdit::new("database");
    rig.rt.update(|s, tx| s.search_if_edited(tx));
    rig.settle();
    assert!(!rig.order().is_empty());
    rig.toggle();
    rig.settle();
    rig.other.clock.advance(5_000);
    rig.rt.update(|s, tx| {
        s.on_event(
            WorkerEvent::ClipCaptured {
                id: old_clip,
                created_at_ms: old_created_at,
            },
            tx,
        );
    });
    rig.settle();
    assert!(
        rig.other.store.list_search_misses(10).unwrap().is_empty(),
        "search with exact hits must not log a search_miss"
    );

    // 3. Secret-shaped queries must NOT log a search_miss.
    for secret in [
        "ghp_1234567890abcdef1234567890abcdef1234",
        "sk-proj-abcdef1234567890",
        "Bearer eyJhbGciOiJIUzI1NiJ9.payload.sig",
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    ] {
        rig.toggle();
        rig.settle();
        rig.rt.state.search_edit = rune::TextEdit::new(secret);
        rig.rt.update(|s, tx| s.search_if_edited(tx));
        rig.settle();
        rig.toggle();
        rig.settle();
        rig.other.clock.advance(5_000);
        rig.rt.update(|s, tx| {
            s.on_event(
                WorkerEvent::ClipCaptured {
                    id: old_clip,
                    created_at_ms: old_created_at,
                },
                tx,
            );
        });
        rig.settle();
        assert!(
            rig.other.store.list_search_misses(10).unwrap().is_empty(),
            "secret-shaped query {secret:?} must not log a search_miss"
        );
    }
}

#[test]
fn a_remote_copy_arriving_after_reopen_keeps_the_panel_open() {
    let mut remote = Remote::new();
    remote.rig.command('c');
    remote.rig.settle();
    assert!(remote.rig.rt.state.is_open());
    assert_eq!(remote.rig.rt.state.notice, Some(Notice::CopiesOnArrival));
    remote.answer(FetchState::Fetching {
        received_bytes: 1,
        total_bytes: 7,
    });
    // Closing and reopening Shelf advances open_gen while the remote fetch is in flight.
    remote.rig.toggle();
    assert!(!remote.rig.rt.state.is_open());
    remote.rig.toggle();
    assert!(remote.rig.rt.state.is_open());

    remote.arrive();
    remote
        .rig
        .until("it is copied", |r| r.clipboard_text() == "charlie");
    remote.rig.settle();
    assert!(
        remote.rig.rt.state.is_open(),
        "stale remote copy from an earlier open must not close the reopened panel"
    );
}

#[test]
fn phone_pairing_flow_selects_ready_peer_builds_qr_and_wipes_secret_on_close_and_hide() {
    use shelf_sync::InboxTokenSummary;

    use crate::worker::{PhoneHostTarget, PhoneHostView};

    let mut rig = Elsewhere::new().open_shelf();

    // Opening Settings triggers RefreshPhonePairing and sets phone_loading.
    rig.rt.update(|s, tx| s.toggle_settings(tx));
    assert!(rig.rt.state.settings_open);
    rig.rt
        .update(|s, tx| s.set_settings_page(crate::state::SettingsPage::Devices, tx));
    rig.settle();
    assert!(
        rig.rt
            .state
            .phone_hosts
            .iter()
            .any(|h| h.target == PhoneHostTarget::Local),
        "opening Settings must probe local phone host"
    );

    // Local is not ready; a ready remote peer arrives and is auto-selected.
    let refresh_gen = rig.rt.state.phone_refresh_gen;
    let peer_target = PhoneHostTarget::Peer {
        endpoint_id: "peer-1".to_owned(),
        name: "home-linux".to_owned(),
    };
    rig.rt.update(|s, tx| {
        s.on_event(
            WorkerEvent::PhoneHostsReset {
                refresh_gen,
                targets: vec![PhoneHostTarget::Local, peer_target.clone()],
            },
            tx,
        );
        s.on_event(
            WorkerEvent::PhoneHostUpdated {
                refresh_gen,
                view: PhoneHostView {
                    target: PhoneHostTarget::Local,
                    host_name: "This computer".to_owned(),
                    inbox_running: false,
                    public_url: None,
                    tokens: Vec::new(),
                    error: None,
                },
            },
            tx,
        );
        s.on_event(
            WorkerEvent::PhoneHostUpdated {
                refresh_gen,
                view: PhoneHostView {
                    target: peer_target.clone(),
                    host_name: "home-linux".to_owned(),
                    inbox_running: true,
                    public_url: Some("https://shelf-host.example.ts.net:8445".to_owned()),
                    tokens: Vec::new(),
                    error: None,
                },
            },
            tx,
        );
    });
    assert_eq!(
        rig.rt.state.phone_selected_target.as_ref(),
        Some(&peer_target)
    );
    assert!(!rig.rt.state.phone_loading);

    // PhoneTokenCreated produces a valid QR bitmap and appends the token summary.
    let token = InboxTokenSummary {
        id: "tok_123456".to_owned(),
        name: "Phone".to_owned(),
        scope: "read-write".to_owned(),
        created_at_ms: 1_766_586_000_000,
        revoked_at_ms: None,
        max_age_secs: Some(86_400),
    };
    let setup_url = "https://shelf-host.example.ts.net:8445/#token=shf_test_pairing_secret";
    let action_gen = rig.rt.state.phone_action_gen;
    rig.rt.update(|s, tx| {
        s.on_event(
            WorkerEvent::PhoneTokenCreated {
                action_gen,
                target: peer_target.clone(),
                host_name: "home-linux".to_owned(),
                token: token.clone(),
                setup_url: setup_url.to_owned(),
            },
            tx,
        );
    });
    let pairing = rig.rt.state.phone_pairing.as_ref().expect("active pairing");
    assert!(pairing.qr_side > 0);
    assert_eq!(
        rig.rt.state.selected_phone_host().unwrap().tokens,
        vec![token.clone()]
    );

    // Settings UI builds cleanly in both Strip and Stack with an active QR image element.
    for mode in [crate::state::ViewMode::Strip, crate::state::ViewMode::Stack] {
        rig.rt.state.view_mode = mode;
        rig.rt.state.settings_open = true;
        rig.rt.state.settings_page = crate::state::SettingsPage::Devices;
        rig.rt.frame(1.0 / 60.0);
        assert!(
            rig.rt.find("phone-pairing-qr").is_some(),
            "QR element missing in {mode:?}"
        );
        assert!(
            rig.rt.find("phone-pairing-done").is_some(),
            "Hide code button missing in {mode:?}"
        );
        assert!(
            rig.rt
                .find_by_role("img", "QR code for phone pairing link")
                .is_ok(),
            "QR img role missing in {mode:?}"
        );
    }

    // Dismissing the pairing code returns to the Devices list where two-step inline Revoke works.
    rig.rt.update(|s, tx| s.dismiss_phone_pairing(tx));
    rig.rt.frame(1.0 / 60.0);
    assert!(rig.rt.state.phone_pairing.is_none());
    rig.rt.update(|s, tx| {
        s.request_revoke_phone_token(
            peer_target.clone(),
            token.id.clone(),
            token.name.clone(),
            tx,
        );
    });
    rig.rt.frame(1.0 / 60.0);
    assert!(rig.rt.state.pending_phone_revoke.is_some());
    assert!(rig.rt.find("phone-revoke-cancel-tok_123456").is_some());
    assert!(rig.rt.find("phone-revoke-confirm-tok_123456").is_some());
    rig.rt.update(|s, tx| s.cancel_revoke_phone_token(tx));
    assert!(rig.rt.state.pending_phone_revoke.is_none());
    rig.rt.update(|s, tx| {
        s.request_revoke_phone_token(
            peer_target.clone(),
            token.id.clone(),
            token.name.clone(),
            tx,
        );
    });
    rig.rt.update(|s, tx| s.confirm_revoke_phone_token(tx));
    assert!(rig.rt.state.pending_phone_revoke.is_none());
    assert!(rig.rt.state.phone_busy);
    rig.rt.update(|s, tx| {
        let action_gen = s.phone_action_gen;
        s.on_event(
            WorkerEvent::PhoneActionError {
                action_gen,
                message: "done".to_owned(),
            },
            tx,
        );
        s.phone_error = None;
    });

    // Re-install pairing and verify closing Settings wipes phone_pairing immediately.
    rig.rt.update(|s, tx| {
        let action_gen = s.phone_action_gen;
        s.on_event(
            WorkerEvent::PhoneTokenCreated {
                action_gen,
                target: peer_target.clone(),
                host_name: "home-linux".to_owned(),
                token: token.clone(),
                setup_url: setup_url.to_owned(),
            },
            tx,
        );
    });
    assert!(rig.rt.state.phone_pairing.is_some());
    rig.rt.update(|s, tx| s.toggle_settings(tx));
    assert!(!rig.rt.state.settings_open);
    assert!(rig.rt.state.phone_pairing.is_none());

    // Reopen Settings, receive another pairing, and verify hiding the Shelf window wipes it too.
    rig.rt.update(|s, tx| {
        s.toggle_settings(tx);
        let action_gen = s.phone_action_gen;
        s.on_event(
            WorkerEvent::PhoneTokenCreated {
                action_gen,
                target: peer_target.clone(),
                host_name: "home-linux".to_owned(),
                token,
                setup_url: setup_url.to_owned(),
            },
            tx,
        );
    });
    assert!(rig.rt.state.phone_pairing.is_some());
    rig.rt.update(|s, tx| s.hide_shelf(tx));
    assert!(!rig.rt.state.is_open());
    assert!(rig.rt.state.phone_pairing.is_none());
}

#[test]
fn copy_phone_pairing_url_writes_concealed_and_handles_failure() {
    use shelf_platform::PlatformError;
    use shelf_sync::InboxTokenSummary;

    use crate::worker::PhoneHostTarget;

    struct FailingClipboard;
    impl ClipboardBackend for FailingClipboard {
        fn change_count(&self) -> Result<i64, PlatformError> {
            Ok(0)
        }
        fn read_snapshot(&self) -> Result<shelf_platform::ClipboardSnapshot, PlatformError> {
            Err(PlatformError::Unavailable("locked".to_owned()))
        }
        fn write_representations(
            &self,
            _reps: &[ClipboardRepresentation],
            _mark_internal: bool,
        ) -> Result<i64, PlatformError> {
            Err(PlatformError::Unavailable("clipboard locked".to_owned()))
        }
    }

    let mut rig = Elsewhere::new().open_shelf();
    rig.rt.update(|s, tx| s.toggle_settings(tx));
    rig.settle();

    let setup_url = "https://shelf-host.example.ts.net:8445/#token=shf_copy_test_secret";
    rig.rt.update(|s, tx| {
        s.phone_selected_target = Some(PhoneHostTarget::Local);
        let action_gen = s.phone_action_gen;
        s.on_event(
            WorkerEvent::PhoneTokenCreated {
                action_gen,
                target: PhoneHostTarget::Local,
                host_name: "This computer".to_owned(),
                token: InboxTokenSummary {
                    id: "tok_copy".to_owned(),
                    name: "Phone".to_owned(),
                    scope: "read-write".to_owned(),
                    created_at_ms: 1_766_586_000_000,
                    revoked_at_ms: None,
                    max_age_secs: Some(86_400),
                },
                setup_url: setup_url.to_owned(),
            },
            tx,
        );
        s.copy_phone_pairing_url(tx);
    });
    assert!(rig.rt.state.phone_pairing.as_ref().unwrap().copied);
    assert!(rig.rt.state.phone_error.is_none());
    let snap = rig.desk.read_snapshot().unwrap();
    assert!(snap.is_concealed);
    assert!(snap.is_internal);

    // Failed clipboard write must leave `copied == false` and surface `phone_error`.
    rig.rt.update(|s, tx| {
        s.phone_pairing.as_mut().unwrap().copied = false;
        s.desktop = Desktop::fake(&rig.desk).with_clipboard(Box::new(FailingClipboard));
        s.copy_phone_pairing_url(tx);
    });
    assert!(!rig.rt.state.phone_pairing.as_ref().unwrap().copied);
    assert!(
        rig.rt
            .state
            .phone_error
            .as_deref()
            .is_some_and(|e| e.contains("clipboard locked")),
        "expected clipboard error, got {:?}",
        rig.rt.state.phone_error
    );
}

#[test]
fn stale_phone_refresh_and_action_events_are_ignored() {
    use shelf_sync::InboxTokenSummary;

    use crate::worker::{PhoneHostTarget, PhoneHostView};

    let tok = |id: &str, name: &str| InboxTokenSummary {
        id: id.to_owned(),
        name: name.to_owned(),
        scope: "read-write".to_owned(),
        created_at_ms: 1_766_586_000_000,
        revoked_at_ms: None,
        max_age_secs: Some(86_400),
    };

    let mut rig = Elsewhere::new().open_shelf();
    rig.rt.update(|s, tx| s.toggle_settings(tx));
    rig.settle();

    let peer_a = PhoneHostTarget::Peer {
        endpoint_id: "peer-a".to_owned(),
        name: "work-mac".to_owned(),
    };
    let peer_b = PhoneHostTarget::Peer {
        endpoint_id: "peer-b".to_owned(),
        name: "home-linux".to_owned(),
    };
    let removed_peer = PhoneHostTarget::Peer {
        endpoint_id: "peer-gone".to_owned(),
        name: "old-box".to_owned(),
    };

    let old_refresh = rig.rt.state.phone_refresh_gen;
    rig.rt.update(|s, tx| {
        s.refresh_phone_pairing(tx);
    });
    let new_refresh = rig.rt.state.phone_refresh_gen;
    assert!(new_refresh > old_refresh);

    // Populate newer refresh state first.
    let current_token = tok("tok_new", "Phone");
    rig.rt.update(|s, tx| {
        s.on_event(
            WorkerEvent::PhoneHostsReset {
                refresh_gen: new_refresh,
                targets: vec![PhoneHostTarget::Local, peer_a.clone(), peer_b.clone()],
            },
            tx,
        );
        s.on_event(
            WorkerEvent::PhoneHostUpdated {
                refresh_gen: new_refresh,
                view: PhoneHostView {
                    target: peer_a.clone(),
                    host_name: "work-mac".to_owned(),
                    inbox_running: true,
                    public_url: Some("https://work-mac.example.ts.net".to_owned()),
                    tokens: vec![current_token.clone()],
                    error: None,
                },
            },
            tx,
        );
        s.on_event(
            WorkerEvent::PhoneHostUpdated {
                refresh_gen: new_refresh,
                view: PhoneHostView {
                    target: peer_b.clone(),
                    host_name: "home-linux".to_owned(),
                    inbox_running: true,
                    public_url: Some("https://home-linux.example.ts.net".to_owned()),
                    tokens: Vec::new(),
                    error: None,
                },
            },
            tx,
        );
    });

    // Stale PhoneHostUpdated (old refresh_gen) and unexpected removed peer must be ignored.
    rig.rt.update(|s, tx| {
        assert!(!s.on_event(
            WorkerEvent::PhoneHostUpdated {
                refresh_gen: old_refresh,
                view: PhoneHostView {
                    target: peer_a.clone(),
                    host_name: "work-mac-stale".to_owned(),
                    inbox_running: false,
                    public_url: None,
                    tokens: Vec::new(),
                    error: Some("stale error".to_owned()),
                },
            },
            tx,
        ));
        assert!(!s.on_event(
            WorkerEvent::PhoneHostUpdated {
                refresh_gen: new_refresh,
                view: PhoneHostView {
                    target: removed_peer.clone(),
                    host_name: "old-box".to_owned(),
                    inbox_running: true,
                    public_url: Some("https://old-box.example.ts.net".to_owned()),
                    tokens: Vec::new(),
                    error: None,
                },
            },
            tx,
        ));
    });
    let host_a = rig
        .rt
        .state
        .phone_hosts
        .iter()
        .find(|h| h.target == peer_a)
        .unwrap();
    assert_eq!(host_a.host_name, "work-mac");
    assert_eq!(host_a.tokens, vec![current_token.clone()]);
    assert!(
        !rig.rt
            .state
            .phone_hosts
            .iter()
            .any(|h| h.target == removed_peer)
    );

    // Start a mint on peer_a, then close+reopen Settings and start a newer action on peer_b.
    rig.rt.update(|s, tx| {
        s.select_phone_host(peer_a.clone(), tx);
        s.pair_phone(tx);
    });
    let stale_action_gen = rig.rt.state.phone_action_gen;
    assert!(rig.rt.state.phone_busy);

    rig.rt.update(|s, tx| {
        s.toggle_settings(tx);
        s.toggle_settings(tx);
        s.select_phone_host(peer_b.clone(), tx);
        s.pair_phone(tx);
    });
    let active_action_gen = rig.rt.state.phone_action_gen;
    assert!(active_action_gen > stale_action_gen);
    assert!(rig.rt.state.phone_busy);

    // Late PhoneTokenCreated from the closed session appends to peer_a's token list so the
    // committed server token stays visible, but must NOT install a QR card or clear phone_busy.
    let stale_tok = tok("tok_stale", "Phone 2");
    rig.rt.update(|s, tx| {
        s.on_event(
            WorkerEvent::PhoneTokenCreated {
                action_gen: stale_action_gen,
                target: peer_a.clone(),
                host_name: "work-mac".to_owned(),
                token: stale_tok.clone(),
                setup_url: "https://work-mac.example.ts.net/#token=shf_stale".to_owned(),
            },
            tx,
        );
        assert!(!s.on_event(
            WorkerEvent::PhoneActionError {
                action_gen: stale_action_gen,
                message: "stale failure".to_owned(),
            },
            tx,
        ));
    });
    assert!(rig.rt.state.phone_pairing.is_none());
    assert!(rig.rt.state.phone_busy);
    assert!(rig.rt.state.phone_error.is_none());
    let host_a = rig
        .rt
        .state
        .phone_hosts
        .iter()
        .find(|h| h.target == peer_a)
        .unwrap();
    assert!(host_a.tokens.iter().any(|t| t.id == stale_tok.id));

    // Late revoke from stale session removes the token from the list, keeping newer phone_busy.
    rig.rt.update(|s, tx| {
        s.on_event(
            WorkerEvent::PhoneTokenRevoked {
                action_gen: stale_action_gen,
                target: peer_a.clone(),
                token_id: stale_tok.id.clone(),
            },
            tx,
        );
    });
    assert!(rig.rt.state.phone_busy);
    let host_a = rig
        .rt
        .state
        .phone_hosts
        .iter()
        .find(|h| h.target == peer_a)
        .unwrap();
    assert!(!host_a.tokens.iter().any(|t| t.id == stale_tok.id));

    // Current action error clears phone_busy and shows the error.
    rig.rt.update(|s, tx| {
        s.on_event(
            WorkerEvent::PhoneActionError {
                action_gen: active_action_gen,
                message: "peer offline".to_owned(),
            },
            tx,
        );
    });
    assert!(!rig.rt.state.phone_busy);
    assert_eq!(rig.rt.state.phone_error.as_deref(), Some("peer offline"));
}

#[test]
fn settings_phone_pairing_with_three_long_hosts_has_no_overflow_at_stack_width() {
    use shelf_sync::InboxTokenSummary;

    use crate::theme::{STACK_HEIGHT, STACK_WIDTH};
    use crate::worker::{PhoneHostTarget, PhoneHostView};

    let other = Elsewhere::new();
    let desk = FakePlatform::new();
    let (worker, fake, clock) = (other.worker(), desk.clone(), other.clock.clone());
    let rt = crate::turns::report_slow_ones(crate::app(crate::spec()))
        .init(move || {
            let mut state = ShelfState::headless_base();
            state.panel = Panel::Closed;
            state.desktop = Desktop::fake(&fake);
            state.clock = clock;
            state.start_capture(Box::new(fake), &worker);
            state.worker = Some(worker);
            state.start_search();
            state
        })
        .headless_runtime((STACK_WIDTH, STACK_HEIGHT), Env::default());
    let mut rig = Rig { rt, desk, other };
    rig.settle();
    rig.toggle();
    rig.settle();
    rig.rt
        .update(|s, tx| s.set_view_mode(crate::state::ViewMode::Stack, tx));
    rig.command(',');
    rig.settle();
    rig.rt
        .update(|s, tx| s.set_settings_page(crate::state::SettingsPage::Devices, tx));
    rig.settle();

    let h1 = PhoneHostTarget::Local;
    let h2 = PhoneHostTarget::Peer {
        endpoint_id: "peer-very-long-1".to_owned(),
        name: "engineering-workstation-alpha.example.internal".to_owned(),
    };
    let h3 = PhoneHostTarget::Peer {
        endpoint_id: "peer-very-long-2".to_owned(),
        name: "studio-secondary-clipboard-relay-macbook-pro".to_owned(),
    };
    let tok = InboxTokenSummary {
        id: "tok_stack_1".to_owned(),
        name: "Phone on a very long device description label".to_owned(),
        scope: "read-write".to_owned(),
        created_at_ms: 1_766_586_000_000,
        revoked_at_ms: None,
        max_age_secs: Some(604_800),
    };
    rig.rt.update(|s, tx| {
        let refresh_gen = s.phone_refresh_gen;
        s.on_event(
            WorkerEvent::PhoneHostsReset {
                refresh_gen,
                targets: vec![h1.clone(), h2.clone(), h3.clone()],
            },
            tx,
        );
        for (target, name) in [
            (h1.clone(), "this-very-long-local-computer-hostname-mac"),
            (h2.clone(), "engineering-workstation-alpha.example.internal"),
            (h3.clone(), "studio-secondary-clipboard-relay-macbook-pro"),
        ] {
            s.on_event(
                WorkerEvent::PhoneHostUpdated {
                    refresh_gen,
                    view: PhoneHostView {
                        target: target.clone(),
                        host_name: name.to_owned(),
                        inbox_running: true,
                        public_url: Some("https://shelf-host.example.ts.net:8445".to_owned()),
                        tokens: if target == h1 {
                            vec![tok.clone()]
                        } else {
                            Vec::new()
                        },
                        error: None,
                    },
                },
                tx,
            );
        }
    });
    rig.turns(3);

    // 1. Devices list state with three long hostnames and an active token.
    assert!(rig.rt.find("phone-host-switcher").is_some());
    assert!(rig.rt.find("pair-phone").is_some());
    let list_overflow = rig.rt.overflow_warnings();
    assert!(
        list_overflow.is_empty(),
        "400px stack devices list overflowed: {list_overflow:?}"
    );
    let list_issues = rig.rt.a11y_audit();
    assert!(
        list_issues.is_empty(),
        "stack devices list a11y: {list_issues:?}"
    );
    for (role, label) in [
        ("button", "Pair a phone"),
        (
            "radio",
            "Use this-very-long-local-computer-hostname-mac for phone pairing",
        ),
        (
            "radio",
            "Use engineering-workstation-alpha.example.internal for phone pairing",
        ),
        (
            "radio",
            "Use studio-secondary-clipboard-relay-macbook-pro for phone pairing",
        ),
        (
            "button",
            "Revoke Phone on a very long device description label",
        ),
    ] {
        let node = rig
            .rt
            .find_by_role(role, label)
            .unwrap_or_else(|e| panic!("missing {role} {label:?}: {e:?}"));
        assert!(
            node.rect[0] >= 0.0 && node.rect[0] + node.rect[2] <= STACK_WIDTH + 0.5,
            "{label} overflows {STACK_WIDTH}px stack width: {:?}",
            node.rect
        );
    }

    // Two-step inline revoke confirmation also audits clean at 400px.
    rig.rt.update(|s, tx| {
        s.request_revoke_phone_token(h1.clone(), tok.id.clone(), tok.name.clone(), tx);
    });
    rig.turns(2);
    assert!(rig.rt.find("phone-revoke-cancel-tok_stack_1").is_some());
    assert!(rig.rt.find("phone-revoke-confirm-tok_stack_1").is_some());
    assert!(
        rig.rt.overflow_warnings().is_empty(),
        "400px stack revoke confirm overflowed: {:?}",
        rig.rt.overflow_warnings()
    );
    assert!(
        rig.rt.a11y_audit().is_empty(),
        "stack revoke confirm a11y: {:?}",
        rig.rt.a11y_audit()
    );
    rig.rt.update(|s, tx| s.cancel_revoke_phone_token(tx));

    // 2. Dedicated Pairing state with QR, Copy link, Hide code, and Back button.
    rig.rt.update(|s, tx| {
        let action_gen = s.phone_action_gen;
        s.on_event(
            WorkerEvent::PhoneTokenCreated {
                action_gen,
                target: h1.clone(),
                host_name: "this-very-long-local-computer-hostname-mac".to_owned(),
                token: tok,
                setup_url: "https://shelf-host.example.ts.net:8445/#token=shf_stack_test_secret"
                    .to_owned(),
            },
            tx,
        );
    });
    rig.turns(3);

    assert!(rig.rt.find("phone-pairing-card").is_some());
    assert!(rig.rt.find("phone-pairing-qr").is_some());
    assert!(rig.rt.find("phone-pairing-back").is_some());
    let overflow = rig.rt.overflow_warnings();
    assert!(
        overflow.is_empty(),
        "400px stack phone pairing overflowed: {overflow:?}"
    );
    let issues = rig.rt.a11y_audit();
    assert!(issues.is_empty(), "stack phone pairing a11y: {issues:?}");

    for (key, label) in [
        ("phone-pairing-back", "‹ Devices"),
        ("phone-copy-link", "Copy link"),
        ("phone-pairing-done", "Hide code"),
        ("done", "Done"),
    ] {
        let node = rig
            .rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(key))
            .unwrap_or_else(|| panic!("missing {key} ({label})"));
        assert!(
            node.rect[0] >= 0.0 && node.rect[0] + node.rect[2] <= STACK_WIDTH + 0.5,
            "{key} ({label}) overflows {STACK_WIDTH}px stack width: {:?}",
            node.rect
        );
    }
}

#[test]
fn layout_switch_inside_settings_keeps_page_confirm_and_pairing_code() {
    use shelf_store::HistoryRetention;
    use shelf_sync::InboxTokenSummary;

    use crate::state::{SettingsPage, ViewMode};
    use crate::worker::PhoneHostTarget;

    let mut rig = Elsewhere::new().open_shelf();
    rig.command(',');
    rig.settle();

    // History page with pending retention confirmation survives Strip <-> Stack toggle.
    rig.rt
        .update(|s, tx| s.set_settings_page(SettingsPage::History, tx));
    rig.rt.state.pending_retention_confirm = Some((HistoryRetention::Week, 7));
    rig.command('\\');
    rig.settle();
    assert_eq!(rig.rt.state.view_mode, ViewMode::Stack);
    assert!(rig.rt.state.settings_open);
    assert_eq!(rig.rt.state.settings_page, SettingsPage::History);
    assert_eq!(
        rig.rt.state.pending_retention_confirm,
        Some((HistoryRetention::Week, 7))
    );

    rig.rt.update(|s, tx| s.set_view_mode(ViewMode::Strip, tx));
    rig.settle();
    assert_eq!(rig.rt.state.view_mode, ViewMode::Strip);
    assert!(rig.rt.state.settings_open);
    assert_eq!(rig.rt.state.settings_page, SettingsPage::History);
    assert_eq!(
        rig.rt.state.pending_retention_confirm,
        Some((HistoryRetention::Week, 7))
    );

    // Devices page with active phone pairing survives Strip <-> Stack toggle.
    rig.rt
        .update(|s, tx| s.set_settings_page(SettingsPage::Devices, tx));
    rig.rt.update(|s, tx| {
        let action_gen = s.phone_action_gen;
        s.on_event(
            WorkerEvent::PhoneTokenCreated {
                action_gen,
                target: PhoneHostTarget::Local,
                host_name: "MacBook".to_owned(),
                token: InboxTokenSummary {
                    id: "tok_layout".to_owned(),
                    name: "Pixel 9".to_owned(),
                    scope: "read-write".to_owned(),
                    created_at_ms: 1_766_586_000_000,
                    revoked_at_ms: None,
                    max_age_secs: Some(86_400),
                },
                setup_url: "https://example.invalid/setup#shelf_layout_token".to_owned(),
            },
            tx,
        );
    });
    assert!(rig.rt.state.phone_pairing.is_some());

    rig.command('\\');
    rig.settle();
    assert_eq!(rig.rt.state.view_mode, ViewMode::Stack);
    assert!(rig.rt.state.settings_open);
    assert_eq!(rig.rt.state.settings_page, SettingsPage::Devices);
    assert!(rig.rt.state.phone_pairing.is_some());

    rig.command('\\');
    rig.settle();
    assert_eq!(rig.rt.state.view_mode, ViewMode::Strip);
    assert!(rig.rt.state.settings_open);
    assert_eq!(rig.rt.state.settings_page, SettingsPage::Devices);
    assert!(rig.rt.state.phone_pairing.is_some());
}

#[test]
fn settings_page_change_wipes_pairing_code_and_pending_confirms() {
    use shelf_store::HistoryRetention;
    use shelf_sync::InboxTokenSummary;

    use crate::state::SettingsPage;
    use crate::worker::PhoneHostTarget;

    let mut rig = Elsewhere::new().open_shelf();
    rig.command(',');
    rig.settle();

    // Switching away from History clears pending_retention_confirm.
    rig.rt
        .update(|s, tx| s.set_settings_page(SettingsPage::History, tx));
    rig.rt.state.pending_retention_confirm = Some((HistoryRetention::Month, 3));
    rig.rt
        .update(|s, tx| s.set_settings_page(SettingsPage::Agents, tx));
    assert_eq!(rig.rt.state.pending_retention_confirm, None);

    // Switching away from Devices clears phone_pairing and pending_phone_revoke.
    rig.rt
        .update(|s, tx| s.set_settings_page(SettingsPage::Devices, tx));
    rig.rt.update(|s, tx| {
        let action_gen = s.phone_action_gen;
        s.on_event(
            WorkerEvent::PhoneTokenCreated {
                action_gen,
                target: PhoneHostTarget::Local,
                host_name: "MacBook".to_owned(),
                token: InboxTokenSummary {
                    id: "tok_wipe".to_owned(),
                    name: "Pixel 9".to_owned(),
                    scope: "read-write".to_owned(),
                    created_at_ms: 1_766_586_000_000,
                    revoked_at_ms: None,
                    max_age_secs: Some(86_400),
                },
                setup_url: "https://example.invalid/setup#shelf_wipe_token".to_owned(),
            },
            tx,
        );
        s.request_revoke_phone_token(
            PhoneHostTarget::Local,
            "tok_wipe".to_owned(),
            "Pixel 9".to_owned(),
            tx,
        );
    });
    assert!(rig.rt.state.phone_pairing.is_some());
    assert!(rig.rt.state.pending_phone_revoke.is_some());

    rig.rt
        .update(|s, tx| s.set_settings_page(SettingsPage::General, tx));
    assert!(rig.rt.state.phone_pairing.is_none());
    assert!(rig.rt.state.pending_phone_revoke.is_none());

    // Escape unwinds step by step: pairing -> pending revoke -> close Settings (and retention confirm -> close).
    rig.rt
        .update(|s, tx| s.set_settings_page(SettingsPage::Devices, tx));
    rig.rt.update(|s, tx| {
        let action_gen = s.phone_action_gen;
        s.on_event(
            WorkerEvent::PhoneTokenCreated {
                action_gen,
                target: PhoneHostTarget::Local,
                host_name: "MacBook".to_owned(),
                token: InboxTokenSummary {
                    id: "tok_esc".to_owned(),
                    name: "Pixel 9".to_owned(),
                    scope: "read-write".to_owned(),
                    created_at_ms: 1_766_586_000_000,
                    revoked_at_ms: None,
                    max_age_secs: Some(86_400),
                },
                setup_url: "https://example.invalid/setup#shelf_esc_token".to_owned(),
            },
            tx,
        );
        s.request_revoke_phone_token(
            PhoneHostTarget::Local,
            "tok_esc".to_owned(),
            "Pixel 9".to_owned(),
            tx,
        );
    });
    rig.press(Key::Escape);
    assert!(rig.rt.state.settings_open);
    assert!(rig.rt.state.phone_pairing.is_none());
    assert!(rig.rt.state.pending_phone_revoke.is_some());

    rig.press(Key::Escape);
    assert!(rig.rt.state.settings_open);
    assert!(rig.rt.state.pending_phone_revoke.is_none());

    rig.rt.state.pending_retention_confirm = Some((HistoryRetention::Week, 2));
    rig.press(Key::Escape);
    assert!(rig.rt.state.settings_open);
    assert!(rig.rt.state.pending_retention_confirm.is_none());

    rig.press(Key::Escape);
    assert!(!rig.rt.state.settings_open);
}

#[test]
fn stack_virtual_rows_loads_past_first_sixty_clips() {
    use crate::theme::{STACK_HEIGHT, STACK_WIDTH};

    let mut other = Elsewhere::new();
    for i in 0..90 {
        other.copy_text(&format!("stack clip number {i:03}"));
    }
    let mut rig = other.open_shelf();
    rig.rt.set_viewport((STACK_WIDTH, STACK_HEIGHT), 1.0);
    rig.rt
        .update(|s, tx| s.set_view_mode(crate::state::ViewMode::Stack, tx));
    rig.settle();
    assert_eq!(rig.rt.state.list.len(), 60, "initial page holds 60 clips");

    // Step through the real virtual list so `on_visible_rows` triggers pagination past 60.
    for _ in 0..55 {
        rig.press(Key::Down);
    }
    rig.until("next page loads past sixty clips", |r| {
        r.rt.state.list.len() > 60
    });
    assert_eq!(rig.rt.state.list.len(), 90);
}

#[test]
fn stack_renders_menu_notice_pairing_preview_and_tab_filters() {
    use crate::away::Whereabouts;
    use crate::menu::CardMenu;
    use crate::model::FilterTab;
    use crate::notice::Notice;
    use crate::theme::{STACK_HEIGHT, STACK_WIDTH};
    use shelf_sync::PairingRequest;

    let mut other = Elsewhere::new();
    other.copy_text("pub fn stack_check() -> bool { true }");
    other.copy_text("plain text clip for stack");
    let desk = FakePlatform::new();
    let (worker, fake, clock) = (other.worker(), desk.clone(), other.clock.clone());
    let rt = crate::turns::report_slow_ones(crate::app(crate::spec()))
        .init(move || {
            let mut state = ShelfState::headless_base();
            state.panel = Panel::Closed;
            state.desktop = Desktop::fake(&fake);
            state.clock = clock;
            state.start_capture(Box::new(fake), &worker);
            state.worker = Some(worker);
            state.start_search();
            state
        })
        .headless_runtime((STACK_WIDTH, STACK_HEIGHT), Env::default());
    let mut rig = Rig { rt, desk, other };
    rig.settle();
    rig.toggle();
    rig.settle();
    rig.rt
        .update(|s, tx| s.set_view_mode(crate::state::ViewMode::Stack, tx));
    rig.turns(3);

    let check = |rig: &mut Rig, label: &str| {
        rig.turns(2);
        let issues = rig.rt.a11y_audit();
        assert!(issues.is_empty(), "{label} a11y: {issues:?}");
        let overflow = rig.rt.overflow_warnings();
        assert!(overflow.is_empty(), "{label} overflow: {overflow:?}");
    };

    // Tab cycles filter tablist cleanly in Stack mode.
    assert!(rig.rt.find("filters").is_some());
    let initial_kind = rig.rt.state.filters.kind;
    rig.press(Key::Tab);
    rig.settle();
    assert_ne!(rig.rt.state.filters.kind, initial_kind);
    check(&mut rig, "stack tab filter");
    rig.rt.state.filters.kind = FilterTab::All;
    rig.settle();

    // Drawn CardMenu renders cleanly inside Stack window.
    rig.rt.update(|s, _tx| {
        if let Some(card) = s.list.selected_card() {
            let mut menu = CardMenu::new(card, Whereabouts::Here);
            menu.drawn_at = Some((120.0, 140.0));
            menu.lit = Some(0);
            s.menu = Some(menu);
        }
    });
    check(&mut rig, "stack menu");
    assert!(rig.rt.find("card-menu").is_some());
    rig.rt.update(|s, _tx| s.menu = None);

    // Notice banner renders cleanly in Stack mode.
    rig.rt
        .update(|s, _tx| s.notice = Some(Notice::MayNotPressKeys));
    check(&mut rig, "stack notice");
    assert!(rig.rt.find("notice").is_some());
    assert_eq!(
        rig.rt.find("notice-action").is_some(),
        cfg!(target_os = "macos")
    );
    rig.rt.update(|s, _tx| s.notice = None);

    // Pending PairingRequest banner renders cleanly in Stack mode.
    rig.rt.update(|s, _tx| {
        s.pairing.push(PairingRequest {
            endpoint_id: "stack-peer-1".to_owned(),
            name: "Work Laptop".to_owned(),
            addrs: Vec::new(),
            code: "482 910".to_owned(),
            requested_at_ms: 1_766_586_000_000,
        });
    });
    check(&mut rig, "stack pairing");
    assert!(rig.rt.find("pairing").is_some());
    rig.rt.update(|s, _tx| s.pairing.clear());

    // Space opens quick preview cleanly inside Stack mode.
    rig.press(Key::Text(" ".to_owned()));
    assert!(rig.rt.state.preview_open);
    check(&mut rig, "stack preview");
}

#[test]
fn stack_preview_paginates_past_sixty_clips() {
    use crate::theme::{STACK_HEIGHT, STACK_WIDTH};

    let mut other = Elsewhere::new();
    for i in 0..100 {
        other.copy_text(&format!("preview clip number {i:03}"));
    }
    let mut rig = other.open_shelf();
    rig.rt.set_viewport((STACK_WIDTH, STACK_HEIGHT), 1.0);
    rig.rt
        .update(|s, tx| s.set_view_mode(crate::state::ViewMode::Stack, tx));
    rig.settle();
    assert_eq!(rig.rt.state.list.len(), 60);

    rig.press(Key::Text(" ".to_owned()));
    rig.settle();
    assert!(rig.rt.state.preview_open);

    for _ in 0..68 {
        rig.press(Key::Down);
        rig.turns(2);
    }
    rig.settle();
    assert!(
        rig.rt.state.list.len() > 60,
        "preview stepping should load past 60 clips, got {}",
        rig.rt.state.list.len()
    );
    assert_eq!(rig.rt.state.list.selected_index(), Some(68));
}

#[test]
fn closing_preview_or_settings_remounts_and_scrolls_selected_clip() {
    use crate::theme::{STACK_HEIGHT, STACK_WIDTH};

    let mut other = Elsewhere::new();
    for i in 0..70 {
        other.copy_text(&format!("scroll clip number {i:03}"));
    }
    let mut rig = other.open_shelf();
    rig.rt.set_viewport((STACK_WIDTH, STACK_HEIGHT), 1.0);
    rig.rt
        .update(|s, tx| s.set_view_mode(crate::state::ViewMode::Stack, tx));
    rig.settle();

    for _ in 0..40 {
        rig.press(Key::Down);
    }
    rig.settle();
    let selected_id = rig.selected().expect("clip at index 40");
    assert_eq!(rig.rt.state.list.selected_index(), Some(40));
    let key = selected_id.to_string();

    let assert_in_view = |rig: &mut Rig, stage: &str| {
        rig.turns(4);
        let rect_of = |rt: &Runtime<ShelfState>, k: &str| {
            rt.elements()
                .iter()
                .find(|e| e.key.as_deref() == Some(k))
                .map(|e| e.rect)
        };
        let list_rect =
            rect_of(&rig.rt, "stack-list").unwrap_or_else(|| panic!("{stage}: stack-list missing"));
        let row_rect = rect_of(&rig.rt, &key)
            .unwrap_or_else(|| panic!("{stage}: selected clip {key} not mounted"));
        let list_top = list_rect[1];
        let list_bottom = list_rect[1] + list_rect[3];
        assert!(
            row_rect[1] >= list_top - 1.0 && row_rect[1] + row_rect[3] <= list_bottom + 1.0,
            "{stage}: row {row_rect:?} outside stack-list {list_rect:?}"
        );
    };

    // Open Preview -> Escape -> selected clip remounted & scrolled into view.
    rig.press(Key::Text(" ".to_owned()));
    rig.settle();
    assert!(rig.rt.state.preview_open);
    rig.press(Key::Escape);
    rig.settle();
    assert!(!rig.rt.state.preview_open);
    assert_in_view(&mut rig, "after closing preview");

    // Open Settings -> Escape -> selected clip remounted & scrolled into view.
    rig.command(',');
    rig.settle();
    assert!(rig.rt.state.settings_open);
    rig.press(Key::Escape);
    rig.settle();
    assert!(!rig.rt.state.settings_open);
    assert_in_view(&mut rig, "after closing settings");
}

#[test]
fn settings_radiogroups_navigate_with_arrow_keys() {
    let mut rig = Elsewhere::new().open_shelf();
    rig.rt.set_viewport((900.0, 520.0), 1.0);
    rig.command(',');
    rig.settle();
    assert!(rig.rt.state.settings_open);

    let focused_key = |rig: &mut Rig| {
        let mut out = None;
        rig.rt.update(|_, tx| out = tx.focused().map(str::to_owned));
        out
    };

    // Move focus from the General rail item into the Layout radiogroup.
    rig.press(Key::Right);
    rig.turns(2);
    assert_eq!(focused_key(&mut rig).as_deref(), Some("layout-strip"));

    // Right / Left inside the radiogroup move focus via Rune's `.focus_group()`.
    rig.press(Key::Right);
    rig.turns(2);
    assert_eq!(focused_key(&mut rig).as_deref(), Some("layout-stack"));

    rig.press(Key::Left);
    rig.turns(2);
    assert_eq!(focused_key(&mut rig).as_deref(), Some("layout-strip"));
}

#[test]
fn settings_devices_right_entry_and_rail_tab_resize_keep_focus() {
    use crate::state::SettingsPage;
    use crate::theme::SETTINGS_RAIL_FROM;

    let mut rig = Elsewhere::new().open_shelf();
    rig.rt.set_viewport((900.0, 520.0), 1.0);
    rig.command(',');
    rig.settle();

    // Force Devices with no ready phone host and loading complete.
    rig.rt.update(|s, tx| {
        s.set_settings_page(SettingsPage::Devices, tx);
        s.phone_hosts.clear();
        s.phone_selected_target = None;
        s.phone_loading = false;
        s.phone_pairing = None;
        s.pairing.clear();
        tx.focus(SettingsPage::Devices.key(), true);
    });
    let focused_key = |rig: &mut Rig| {
        let mut out = None;
        rig.rt.update(|_, tx| out = tx.focused().map(str::to_owned));
        out
    };

    rig.turns(3);
    rig.press(Key::Right);
    rig.turns(2);
    assert_eq!(focused_key(&mut rig).as_deref(), Some("phones-refresh"));

    // Resizing across SETTINGS_RAIL_FROM (900 -> 400 -> 900) keeps non-None focus on all 4 pages.
    let wide = (SETTINGS_RAIL_FROM + 300.0, 520.0);
    let narrow = (SETTINGS_RAIL_FROM - 200.0, 520.0);
    for page in SettingsPage::ALL {
        rig.rt.set_viewport(wide, 1.0);
        rig.rt.update(|s, tx| {
            s.set_settings_page(page, tx);
            tx.focus(page.key(), true);
        });
        rig.turns(3);
        assert!(
            focused_key(&mut rig).is_some(),
            "{page:?} lost focus at wide viewport"
        );

        rig.rt.set_viewport(narrow, 1.0);
        rig.turns(4);
        assert!(
            focused_key(&mut rig).is_some(),
            "{page:?} lost focus after resizing wide -> narrow"
        );

        rig.rt.set_viewport(wide, 1.0);
        rig.turns(4);
        assert!(
            focused_key(&mut rig).is_some(),
            "{page:?} lost focus after resizing narrow -> wide"
        );
    }
}

#[test]
fn stack_text_scale_change_reanchors_selected_row_on_screen() {
    use crate::theme::{STACK_HEIGHT, STACK_WIDTH};

    let mut other = Elsewhere::new();
    for i in 0..80 {
        other.copy_text(&format!("scale clip number {i:03}"));
    }
    let mut rig = other.open_shelf();
    rig.rt.set_viewport((STACK_WIDTH, STACK_HEIGHT), 1.0);
    rig.rt
        .update(|s, tx| s.set_view_mode(crate::state::ViewMode::Stack, tx));
    rig.settle();

    for _ in 0..65 {
        rig.press(Key::Down);
        rig.turns(2);
    }
    rig.settle();
    assert_eq!(rig.rt.state.list.selected_index(), Some(65));
    let selected_id = rig.selected().expect("selected clip at 65");
    let key = selected_id.to_string();

    rig.rt.set_system_text_scale(2.0);
    rig.settle();

    let rect_of = |rt: &Runtime<ShelfState>, k: &str| {
        rt.elements()
            .iter()
            .find(|e| e.key.as_deref() == Some(k))
            .map(|e| e.rect)
    };
    let list_rect = rect_of(&rig.rt, "stack-list").expect("stack-list present");
    let row_rect = rect_of(&rig.rt, &key)
        .expect("selected row at index 65 should stay mounted after text scale 2.0");
    assert!(
        row_rect[1] >= list_rect[1] - 1.0 && row_rect[1] + row_rect[3] <= STACK_HEIGHT + 1.0,
        "selected row {row_rect:?} drifted outside {STACK_HEIGHT}pt viewport (list {list_rect:?})"
    );
}

#[test]
fn space_during_preview_types_space_when_search_is_non_empty() {
    let mut other = Elsewhere::new();
    other.copy_text("clip number one");
    other.copy_text("clip number two");
    let mut rig = other.open_shelf();
    rig.press(Key::Text(" ".to_owned()));
    rig.settle();
    assert!(rig.rt.state.preview_open);

    rig.type_text("clip number");
    rig.settle();
    assert_eq!(rig.rt.state.search_edit.text, "clip number");
    assert!(
        rig.rt.state.preview_open,
        "typing space with non-empty search must not close preview"
    );
}

#[test]
fn confirm_revoke_while_phone_busy_preserves_pending_revoke() {
    use crate::worker::PhoneHostTarget;

    let mut rig = Elsewhere::new().open_shelf();
    rig.rt.update(|s, tx| {
        s.request_revoke_phone_token(
            PhoneHostTarget::Local,
            "tok_busy_test".to_owned(),
            "Pixel 9".to_owned(),
            tx,
        );
        s.phone_busy = true;
        s.confirm_revoke_phone_token(tx);
    });
    assert!(
        rig.rt.state.pending_phone_revoke.is_some(),
        "confirm_revoke_phone_token while phone_busy must not consume pending_phone_revoke"
    );
    assert_eq!(
        rig.rt
            .state
            .pending_phone_revoke
            .as_ref()
            .map(|p| p.token_id.as_str()),
        Some("tok_busy_test")
    );
}

#[test]
fn narrow_menu_at_320_and_200_percent_text_has_no_overflow() {
    use crate::away::Whereabouts;
    use crate::menu::CardMenu;

    let mut other = Elsewhere::new();
    other.copy_text("https://example.com/a-page-with-a-menu");
    let mut rig = other.open_shelf();
    rig.rt.set_viewport((320.0, 480.0), 1.0);
    rig.rt.set_system_text_scale(2.0);
    rig.rt
        .update(|s, tx| s.set_view_mode(crate::state::ViewMode::Stack, tx));
    rig.settle();
    rig.rt.update(|s, _tx| {
        if let Some(card) = s.list.selected_card() {
            let mut card = card.as_ref().clone();
            card.plain_differs = true;
            let mut menu = CardMenu::new(&card, Whereabouts::Here);
            menu.drawn_at = Some((12.0, 40.0));
            menu.lit = Some(0);
            s.menu = Some(menu);
        }
    });
    rig.turns(4);
    assert!(rig.rt.find("card-menu").is_some());
    let overflow = rig.rt.overflow_warnings();
    assert!(
        overflow.is_empty(),
        "320x480 @ 2.0 menu overflowed: {overflow:?}"
    );
}
