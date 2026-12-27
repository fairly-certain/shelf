//! Headless background clipboard watcher (`shelf watch`).
//!
//! Runs with zero GUI dependencies. One thread looks at the clipboard: it polls `change_count()` in
//! O(1) with zero idle allocations, and hands new copies on. A second one owns the store: it
//! stores the copies (skipping password managers), notifies any running UI over `shelf.sock`,
//! erases clips that agents deleted a while ago, and trims SQLite scratch memory during idle
//! periods. The store can keep it waiting for seconds, and a copy made in that time is replaced by
//! the next one, so the looking must not wait with it.

use std::io::Write;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::time::Duration;

use shelf_core::{Clock, WireErrorCode};
use shelf_platform::{ClipboardBackend, ClipboardSnapshot};
use shelf_protocol::DeviceId;
use shelf_store::{
    IngestOptions, IngestOutcome, IngestSourceApp, RawRepresentation, ShelfStore, StoreError,
    ingest_clipboard_items,
};

use crate::ipc::{ShelfNotifyEvent, notify_listener};
use crate::ops::{CmdError, tidy};

/// How often to erase clips whose undo time is over.
const TIDY_EVERY_MS: u64 = 60_000;
/// Copies held while the store is busy. When it is full, the watcher looks again later.
const MAX_WAITING_COPIES: usize = 32;
/// How long to leave a full disk before trying again.
const DISK_FULL_WAIT: Duration = Duration::from_secs(5);

/// Configuration for the headless clipboard watcher loop.
#[derive(Debug, Clone)]
pub struct WatchConfig {
    pub data_dir: PathBuf,
    pub device_id: DeviceId,
    pub poll_interval: Duration,
    /// Optional finite tick bound (used in tests and bounded smoke checks).
    pub max_ticks: Option<u64>,
}

/// Summary counters returned when a bounded `watch` run stops.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct WatchStats {
    pub ticks: u64,
    pub captures: u64,
    pub skipped_internal: u64,
    pub skipped_privacy: u64,
    /// Copies that could not be stored. Each was reported on stderr.
    pub failed: u64,
}

/// What the looking thread asks of the one that owns the store.
enum Job {
    Store(Box<ClipboardSnapshot>),
    Tidy,
    TrimMemory,
}

/// Runs the headless clipboard capture loop until `max_ticks` is reached (or forever if `None`).
pub fn run_watch_loop(
    store: &mut ShelfStore,
    clipboard: &dyn ClipboardBackend,
    clock: &dyn Clock,
    config: &WatchConfig,
) -> Result<WatchStats, CmdError> {
    let (jobs, to_do) = sync_channel(MAX_WAITING_COPIES);
    std::thread::scope(|threads| {
        let keeper = threads.spawn(move || keep(store, &to_do, clock, config));
        let seen = look(clipboard, &jobs, clock, config);
        drop(jobs);
        let kept = keeper.join().map_err(|_| stopped())?;
        let seen = seen?;
        Ok(WatchStats {
            ticks: seen.ticks,
            skipped_internal: seen.skipped_internal,
            ..kept
        })
    })
}

fn stopped() -> CmdError {
    CmdError::new(
        WireErrorCode::Internal,
        "the part that stores copies stopped",
    )
}

/// Looks at the clipboard until `max_ticks` is reached. Never waits for the store.
#[expect(
    clippy::disallowed_methods,
    reason = "home(time): headless watch daemon poll interval sleep"
)]
fn look(
    clipboard: &dyn ClipboardBackend,
    jobs: &SyncSender<Job>,
    clock: &dyn Clock,
    config: &WatchConfig,
) -> Result<WatchStats, CmdError> {
    // Returns whether there was room for the job.
    let ask = |job| match jobs.try_send(job) {
        Ok(()) => Ok(true),
        Err(TrySendError::Full(_)) => Ok(false),
        Err(TrySendError::Disconnected(_)) => Err(stopped()),
    };
    let mut last_change_count = clipboard.change_count().ok();
    // The copy that was last said to be unreadable, which is said once.
    let mut reported = None;
    let mut last_tidy_ms = None;
    let mut idle_ticks: u64 = 0;
    let mut stats = WatchStats::default();

    while config.max_ticks.is_none_or(|max| stats.ticks < max) {
        if stats.ticks > 0 {
            std::thread::sleep(config.poll_interval);
        }
        stats.ticks += 1;

        let now = clock.now_unix_ms();
        if last_tidy_ms.is_none_or(|last| now.abs_diff(last) >= TIDY_EVERY_MS) && ask(Job::Tidy)? {
            last_tidy_ms = Some(now);
        }

        if let Ok(current) = clipboard.change_count()
            && last_change_count != Some(current)
        {
            idle_ticks = 0;
            // Only a copy that was handed on counts as seen. Any other is still on the clipboard,
            // so the next look tries again.
            match clipboard.read_snapshot() {
                Ok(snap) => {
                    if snap.is_internal {
                        stats.skipped_internal += 1;
                    } else if !snap.items.is_empty() && !ask(Job::Store(Box::new(snap)))? {
                        continue;
                    }
                    last_change_count = Some(current);
                }
                Err(why) if reported != Some(current) => {
                    reported = Some(current);
                    report(&format!("a copy could not be read: {why}"));
                }
                Err(_) => {}
            }
        } else {
            idle_ticks += 1;
            // Every ~60 s of idle time at 250 ms polling, trim SQLite memory cleanly.
            if idle_ticks == 240 {
                let _ = ask(Job::TrimMemory)?;
            }
        }
    }
    Ok(stats)
}

/// Does the jobs in turn until the looking thread is gone and none are left.
fn keep(
    store: &mut ShelfStore,
    jobs: &Receiver<Job>,
    clock: &dyn Clock,
    config: &WatchConfig,
) -> WatchStats {
    let mut stats = WatchStats::default();
    for job in jobs {
        let snap = match job {
            Job::Store(snap) => {
                drop(store.sync_cached_settings());
                *snap
            }
            Job::Tidy => {
                if let Err(err) = store.sync_cached_settings() {
                    report(&format!("cached settings sync failed: {err}"));
                }
                tidy(store, &config.data_dir, clock);
                continue;
            }
            Job::TrimMemory => {
                drop(store.trim_memory());
                continue;
            }
        };
        match ingest(store, snap, clock, config) {
            Ok(IngestOutcome::Stored { item, .. }) => {
                stats.captures += 1;
                let _ = notify_listener(
                    &config.data_dir,
                    &ShelfNotifyEvent::ItemStored {
                        item_id: item.id,
                        copied_live: false,
                    },
                );
            }
            Ok(IngestOutcome::SkippedByPrivacy) => stats.skipped_privacy += 1,
            Ok(IngestOutcome::Empty | IngestOutcome::Unreadable { .. }) => {}
            Err(why) => {
                stats.failed += 1;
                report(&format!("a copy was not stored: {why}"));
            }
        }
    }
    stats
}

/// Stores one copy. Waits for as long as another process has the store or the disk is full,
/// because by then this may be the only place that still has it.
#[expect(
    clippy::disallowed_methods,
    reason = "home(time): waits for room on the disk, on the thread that owns the store"
)]
fn ingest(
    store: &mut ShelfStore,
    snap: ClipboardSnapshot,
    clock: &dyn Clock,
    config: &WatchConfig,
) -> Result<IngestOutcome, StoreError> {
    let raw_items: Vec<Vec<RawRepresentation>> = snap
        .items
        .into_iter()
        .map(|item| {
            item.into_iter()
                .map(|rep| RawRepresentation {
                    uti: rep.uti,
                    bytes: rep.bytes,
                })
                .collect()
        })
        .collect();
    let source_app = snap.source_app.map(|a| IngestSourceApp {
        bundle_id: a.bundle_id,
        name: a.name,
        accent_argb: None,
        icon_png: a.icon_png,
    });
    let mut waiting = false;
    loop {
        // Loaded each time, so an app the user has just told Shelf to ignore is ignored.
        let done = store.load_privacy_policy().and_then(|privacy| {
            ingest_clipboard_items(
                store,
                &raw_items,
                source_app.as_ref(),
                &privacy,
                &config.device_id,
                clock,
                &IngestOptions::default(),
            )
        });
        match &done {
            // SQLite has already waited a few seconds for the lock.
            Err(why @ (StoreError::Busy | StoreError::DiskFull)) => {
                if !std::mem::replace(&mut waiting, true) {
                    report(&format!("waiting to store a copy: {why}"));
                }
                if matches!(why, StoreError::DiskFull) {
                    std::thread::sleep(DISK_FULL_WAIT);
                }
            }
            _ => return done,
        }
    }
}

fn report(what: &str) {
    drop(writeln!(std::io::stderr().lock(), "shelf: {what}"));
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::ops::UNDO_TIME_MS;
    use shelf_core::{FakeClock, ParsedQuery};
    use shelf_platform::{ClipboardRepresentation, ClipboardSnapshot, FakePlatform, PlatformError};
    use shelf_store::StoreConfig;

    fn text(words: &str) -> ClipboardRepresentation {
        ClipboardRepresentation {
            uti: "public.utf8-plain-text".into(),
            bytes: words.as_bytes().to_vec(),
        }
    }

    fn copy(fake: &FakePlatform, words: &str) {
        let _ = fake.simulate_user_copy(vec![text(words)], None);
    }

    /// A clipboard that someone uses while it is being watched.
    struct Busy<F> {
        fake: FakePlatform,
        looks: Cell<u64>,
        /// Called just before each look with its number. Look 0 learns what was there already.
        happens: F,
    }

    impl<F: Fn(u64, &FakePlatform) + Send> ClipboardBackend for Busy<F> {
        fn change_count(&self) -> Result<i64, PlatformError> {
            (self.happens)(self.looks.replace(self.looks.get() + 1), &self.fake);
            self.fake.change_count()
        }
        fn read_snapshot(&self) -> Result<ClipboardSnapshot, PlatformError> {
            self.fake.read_snapshot()
        }
        fn write_representations(
            &self,
            representations: &[ClipboardRepresentation],
            internal: bool,
        ) -> Result<i64, PlatformError> {
            self.fake.write_representations(representations, internal)
        }
    }

    /// A store in a throwaway folder, and a clock that moves only when told to.
    struct Desk {
        dir: tempfile::TempDir,
        store: ShelfStore,
        clock: Arc<FakeClock>,
    }

    impl Desk {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let config = StoreConfig::new(dir.path().to_path_buf());
            Self {
                store: ShelfStore::open(&config, DeviceId::new("mac-test")).unwrap(),
                dir,
                clock: Arc::new(FakeClock::new(1_766_586_000_000)),
            }
        }

        fn watch(
            &mut self,
            looks: u64,
            every_ms: u64,
            happens: impl Fn(u64, &FakePlatform) + Send,
        ) -> WatchStats {
            let clipboard = Busy {
                fake: FakePlatform::new(),
                looks: Cell::new(0),
                happens,
            };
            let config = WatchConfig {
                data_dir: self.dir.path().to_path_buf(),
                device_id: DeviceId::new("mac-test"),
                poll_interval: Duration::from_millis(every_ms),
                max_ticks: Some(looks),
            };
            run_watch_loop(&mut self.store, &clipboard, self.clock.as_ref(), &config).unwrap()
        }

        /// A clip an agent has just deleted.
        fn deleted_clip(&mut self) -> shelf_protocol::ItemId {
            self.watch(1, 0, |look, fake| {
                if look == 1 {
                    copy(fake, "unwanted");
                }
            });
            let id = self.store.latest_item(None, None).unwrap().unwrap().id;
            assert!(self.store.hide_item(id, self.clock.as_ref()).unwrap());
            id
        }

        #[expect(
            clippy::disallowed_methods,
            reason = "home(sqlite): plays another program with the history open"
        )]
        fn another_program(&self) -> rusqlite::Connection {
            rusqlite::Connection::open(self.store.db_path()).unwrap()
        }

        fn stored(&self) -> Vec<String> {
            let page = self.store.search(&ParsedQuery::default(), 50, 0).unwrap();
            let mut stored: Vec<_> = page.items.into_iter().map(|i| i.preview_text).collect();
            stored.sort_unstable();
            stored
        }
    }

    #[test]
    fn copies_are_captured_as_they_happen_except_shelfs_own_and_private_ones() {
        let mut desk = Desk::new();
        let stats = desk.watch(5, 0, |look, fake| match look {
            0 => copy(fake, "already there"),
            1 => copy(fake, "first"),
            2 => drop(fake.write_plain_text("from shelf", true)),
            3 => {
                let concealed = ClipboardRepresentation {
                    uti: "org.nspasteboard.ConcealedType".into(),
                    bytes: Vec::new(),
                };
                let _ = fake.simulate_user_copy(vec![text("hunter2"), concealed], None);
            }
            5 => copy(fake, "second"),
            _ => {}
        });
        assert_eq!(
            stats,
            WatchStats {
                ticks: 5,
                captures: 2,
                skipped_internal: 1,
                skipped_privacy: 1,
                failed: 0,
            }
        );
        assert_eq!(desk.stored(), ["first", "second"]);
    }

    /// Longer than SQLite itself waits for a lock.
    #[test]
    fn copies_made_while_the_store_is_locked_are_all_kept() {
        let mut desk = Desk::new();
        desk.store
            .set_busy_wait_for_test(Duration::from_millis(200))
            .unwrap();
        let locked = Mutex::new(Some(desk.another_program()));
        let stats = desk.watch(16, 25, |look, fake| match look {
            1 => {
                let program = locked.lock().unwrap();
                program
                    .as_ref()
                    .unwrap()
                    .execute_batch("BEGIN IMMEDIATE")
                    .unwrap();
                copy(fake, "one");
            }
            2 => copy(fake, "two"),
            12 => drop(locked.lock().unwrap().take()),
            _ => {}
        });
        assert_eq!((stats.captures, stats.failed), (2, 0));
        assert_eq!(desk.stored(), ["one", "two"]);
    }

    #[test]
    fn copies_made_while_an_erase_waits_for_a_reader_are_all_kept() {
        let mut desk = Desk::new();
        desk.deleted_clip();
        desk.clock.advance(UNDO_TIME_MS);
        let reader = desk.another_program();
        reader
            .execute_batch("BEGIN; SELECT count(*) FROM items;")
            .unwrap();
        // Someone who copies by the clock on the wall, whatever the watcher is doing.
        let (hand_over, clipboard) = std::sync::mpsc::channel::<FakePlatform>();
        let stats = std::thread::scope(|threads| {
            threads.spawn(move || {
                let theirs = clipboard.recv().unwrap();
                for words in ["one", "two", "three"] {
                    let pause = clipboard.recv_timeout(Duration::from_millis(300));
                    assert!(pause.is_err());
                    copy(&theirs, words);
                }
            });
            desk.watch(30, 50, move |look, watched| {
                if look == 0 {
                    hand_over.send(watched.clone()).unwrap();
                }
            })
        });
        assert_eq!(stats.captures, 3);
        assert_eq!(desk.stored(), ["one", "three", "two"]);
    }

    #[test]
    fn a_clip_an_agent_deleted_is_erased_once_its_undo_time_is_over() {
        let mut desk = Desk::new();
        let id = desk.deleted_clip();
        desk.clock.advance(UNDO_TIME_MS - 1);
        desk.watch(1, 0, |_, _| {});
        assert!(desk.store.get_item(id).unwrap().is_some());
        desk.clock.advance(1);
        desk.watch(1, 0, |_, _| {});
        assert!(desk.store.get_item(id).unwrap().is_none());
    }

    /// `--interval-ms 60000`: few looks, but time passes all the same.
    #[test]
    fn a_slow_watcher_erases_as_soon_as_a_quick_one() {
        let mut desk = Desk::new();
        let id = desk.deleted_clip();
        let clock = Arc::clone(&desk.clock);
        desk.watch(12, 0, move |_, _| {
            clock.advance(60_000);
        });
        assert!(desk.store.get_item(id).unwrap().is_none());
    }
}
