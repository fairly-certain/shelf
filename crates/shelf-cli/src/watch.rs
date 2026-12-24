//! Headless background clipboard watcher (`shelf watch`).
//!
//! Runs with zero GUI dependencies: polls `change_count()` in O(1) with zero idle allocations,
//! skips `SHELF_INTERNAL_UTI` writes and password managers, ingests new copies into `ShelfStore`,
//! notifies any running UI over `shelf.sock`, erases clips that agents deleted a while ago, and
//! trims SQLite scratch memory during idle periods.

use std::path::PathBuf;
use std::time::Duration;

use shelf_core::Clock;
use shelf_platform::ClipboardBackend;
use shelf_protocol::DeviceId;
use shelf_store::{
    IngestOptions, IngestOutcome, IngestSourceApp, RawRepresentation, ShelfStore,
    ingest_clipboard_items,
};

use crate::ipc::{ShelfNotifyEvent, notify_listener};
use crate::ops::CmdError;

/// How long a clip an agent deleted can still be brought back on a machine without the app. The
/// app erases on its own timer, which may be shorter.
const UNDO_TIME_MS: u64 = 10 * 60_000;
/// Looks between erasing rounds: about a minute at the default interval.
const ERASE_EVERY_TICKS: u64 = 240;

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
}

/// Runs the headless clipboard capture loop until `max_ticks` is reached (or forever if `None`).
#[expect(
    clippy::disallowed_methods,
    reason = "home(time): headless watch daemon poll interval sleep"
)]
pub fn run_watch_loop(
    store: &mut ShelfStore,
    clipboard: &dyn ClipboardBackend,
    clock: &dyn Clock,
    config: &WatchConfig,
) -> Result<WatchStats, CmdError> {
    let privacy = store.load_privacy_policy()?;
    let mut last_change_count = clipboard.change_count().ok();
    let mut idle_ticks: u64 = 0;
    let mut stats = WatchStats::default();

    loop {
        if let Some(max) = config.max_ticks
            && stats.ticks >= max
        {
            break;
        }
        if stats.ticks.is_multiple_of(ERASE_EVERY_TICKS) {
            // What fails now, such as on a busy store, is tried again next time.
            let cutoff = clock.now_unix_ms().saturating_sub(UNDO_TIME_MS);
            drop(store.erase_hidden_older_than(cutoff, clock));
        }
        stats.ticks += 1;

        if let Ok(current) = clipboard.change_count()
            && last_change_count != Some(current)
        {
            if let Ok(snap) = clipboard.read_snapshot() {
                last_change_count = Some(current);
                idle_ticks = 0;
                if snap.is_internal {
                    stats.skipped_internal += 1;
                } else if !snap.items.is_empty() {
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
                    match ingest_clipboard_items(
                        store,
                        &raw_items,
                        source_app.as_ref(),
                        &privacy,
                        &config.device_id,
                        clock,
                        &IngestOptions::default(),
                    ) {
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
                        Ok(IngestOutcome::SkippedByPrivacy) => {
                            stats.skipped_privacy += 1;
                        }
                        Ok(IngestOutcome::Empty | IngestOutcome::Unreadable { .. }) | Err(_) => {}
                    }
                }
            }
        } else {
            idle_ticks += 1;
            // Every ~60 s of idle time at 250 ms polling, trim SQLite memory cleanly.
            if idle_ticks == 240 {
                drop(store.trim_memory());
            }
        }

        if let Some(max) = config.max_ticks
            && stats.ticks >= max
        {
            break;
        }
        std::thread::sleep(config.poll_interval);
    }

    Ok(stats)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::VecDeque;

    use super::*;
    use shelf_core::{FakeClock, ParsedQuery};
    use shelf_platform::{ClipboardRepresentation, ClipboardSnapshot, FakePlatform, PlatformError};
    use shelf_store::StoreConfig;

    fn text(words: &str) -> ClipboardRepresentation {
        ClipboardRepresentation {
            uti: "public.utf8-plain-text".into(),
            bytes: words.as_bytes().to_vec(),
        }
    }

    fn copy(fake: &FakePlatform, formats: Vec<ClipboardRepresentation>) {
        let _ = fake.simulate_user_copy(formats, None);
    }

    /// A clipboard that someone uses while it is being watched: each look finds what came next.
    struct Busy {
        fake: FakePlatform,
        coming: RefCell<VecDeque<fn(&FakePlatform)>>,
    }

    impl ClipboardBackend for Busy {
        fn change_count(&self) -> Result<i64, PlatformError> {
            if let Some(happens) = self.coming.borrow_mut().pop_front() {
                happens(&self.fake);
            }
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

    /// Watches while `coming` happens, one step before each look. The first look is the one that
    /// learns what was there already.
    fn watch(
        store: &mut ShelfStore,
        dir: &std::path::Path,
        clock: &FakeClock,
        coming: &[fn(&FakePlatform)],
    ) -> WatchStats {
        let clipboard = Busy {
            fake: FakePlatform::new(),
            coming: RefCell::new(coming.iter().copied().collect()),
        };
        let config = WatchConfig {
            data_dir: dir.to_path_buf(),
            device_id: DeviceId::new("mac-test"),
            poll_interval: Duration::ZERO,
            max_ticks: Some(coming.len() as u64 - 1),
        };
        run_watch_loop(store, &clipboard, clock, &config).unwrap()
    }

    fn open(dir: &std::path::Path) -> ShelfStore {
        let config = StoreConfig::new(dir.to_path_buf());
        ShelfStore::open(&config, DeviceId::new("mac-test")).unwrap()
    }

    #[test]
    fn copies_are_captured_as_they_happen_except_shelfs_own_and_private_ones() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path());
        let clock = FakeClock::new(1_766_586_000_000);
        let stats = watch(
            &mut store,
            dir.path(),
            &clock,
            &[
                |fake| copy(fake, vec![text("already there")]),
                |fake| copy(fake, vec![text("first")]),
                |fake| drop(fake.write_plain_text("from shelf", true)),
                |fake| {
                    let concealed = ClipboardRepresentation {
                        uti: "org.nspasteboard.ConcealedType".into(),
                        bytes: Vec::new(),
                    };
                    copy(fake, vec![text("hunter2"), concealed]);
                },
                |_| {},
                |fake| copy(fake, vec![text("second")]),
            ],
        );
        assert_eq!(
            stats,
            WatchStats {
                ticks: 5,
                captures: 2,
                skipped_internal: 1,
                skipped_privacy: 1
            }
        );
        let page = store.search(&ParsedQuery::default(), 10, 0).unwrap();
        let mut stored: Vec<&str> = page.items.iter().map(|i| i.preview_text.as_str()).collect();
        stored.sort_unstable();
        assert_eq!(stored, ["first", "second"]);
    }

    #[test]
    fn a_clip_an_agent_deleted_is_erased_once_its_undo_time_is_over() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path());
        let clock = FakeClock::new(1_766_586_000_000);
        let look: &[fn(&FakePlatform)] = &[|_| {}, |_| {}];
        watch(
            &mut store,
            dir.path(),
            &clock,
            &[|_| {}, |fake| copy(fake, vec![text("unwanted")])],
        );
        let id = store.latest_item(None, None).unwrap().unwrap().id;
        assert!(store.hide_item(id, &clock).unwrap());

        clock.advance(UNDO_TIME_MS - 1);
        watch(&mut store, dir.path(), &clock, look);
        assert!(store.get_item(id).unwrap().is_some());
        clock.advance(1);
        watch(&mut store, dir.path(), &clock, look);
        assert!(store.get_item(id).unwrap().is_none());
    }
}
