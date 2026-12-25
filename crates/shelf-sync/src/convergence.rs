//! Three devices, everything a person can do to a clip, and sync in any order: once they have all
//! heard from each other, they show the same clips in the same order with the same titles and
//! stars. Two of them began by importing the same old history, which others hear of clip by clip.

use std::collections::HashSet;

use shelf_core::{Clock, FakeClock, ParsedQuery, PrivacyPolicy};
use shelf_protocol::{ClipItem, DeviceId, ItemId};
use shelf_store::{
    DedupeMode, IngestOptions, IngestOutcome, RawRepresentation, ShelfStore, StagedFile,
    StoreConfig, ingest_clipboard_items,
};

use crate::engine::{apply_received_batch, collect_outgoing_batch, decode_ops_json};

const DEVICES: usize = 3;
/// Roughly how long a delete can be undone.
const UNDO_MS: u64 = 60_000;
const START_MS: u64 = 1_766_586_000_000;

/// Repeatable random numbers.
struct Dice(blake3::OutputReader);

impl Dice {
    fn new(seed: u64) -> Self {
        Self(
            blake3::Hasher::new()
                .update(&seed.to_le_bytes())
                .finalize_xof(),
        )
    }

    fn below(&mut self, n: u64) -> u64 {
        let mut bytes = [0; 8];
        self.0.fill(&mut bytes);
        u64::from_le_bytes(bytes) % n
    }

    fn pick<T: Copy>(&mut self, from: &[T]) -> Option<T> {
        let len = u64::try_from(from.len()).unwrap();
        (len > 0).then(|| from[usize::try_from(self.below(len)).unwrap()])
    }
}

struct Device {
    store: ShelfStore,
    id: DeviceId,
    /// Runs with the others but reads up to five minutes differently.
    clock: FakeClock,
    hidden: Vec<ItemId>,
    /// How far this device has read each other one, when it pulled and when it was pushed to.
    heard: [[i64; 2]; DEVICES],
    _dir: tempfile::TempDir,
}

impl Device {
    #[expect(
        clippy::disallowed_methods,
        reason = "the store dies with the test, and waiting for the drive is most of its time"
    )]
    fn new(n: u64, dice: &mut Dice) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let id = DeviceId::new(format!("device:{n}"));
        let config = StoreConfig::new(dir.path().to_path_buf());
        Self {
            store: ShelfStore::open_for_test_without_drive(&config, id.clone()).unwrap(),
            id,
            clock: FakeClock::new(START_MS + dice.below(300_000)),
            hidden: Vec::new(),
            heard: [[0; 2]; DEVICES],
            _dir: dir,
        }
    }

    fn copy(&mut self, words: &str) {
        let outcome = ingest_clipboard_items(
            &mut self.store,
            &[vec![RawRepresentation {
                uti: "public.utf8-plain-text".into(),
                bytes: words.as_bytes().to_vec(),
            }]],
            None,
            &PrivacyPolicy::default(),
            &self.id,
            &self.clock,
            &IngestOptions::default(),
        );
        assert!(matches!(outcome, Ok(IngestOutcome::Stored { .. })));
    }

    fn shown(&self) -> Vec<ClipItem> {
        let all = ParsedQuery::default();
        self.store.search(&all, 10_000, 0).unwrap().items
    }

    fn import(&mut self, history: &Self) {
        let clips = history.shown();
        let blobs = self.store.blobs();
        let files: Vec<StagedFile> = clips
            .iter()
            .map(|clip| blobs.stage_blob(clip.preview_text.as_bytes()).unwrap())
            .collect();
        let mode = DedupeMode::PreserveHistory;
        self.store
            .insert_batch(&clips, &files, mode, &self.clock, false)
            .unwrap();
    }

    fn act(&mut self, dice: &mut Dice) {
        let shown: Vec<ItemId> = self.shown().iter().map(|item| item.id).collect();
        let clip = dice.pick(&shown);
        let action = dice.below(100);
        match (action, clip) {
            (0..30, _) | (_, None) => self.copy(&format!("text {}", dice.below(12))),
            (30..50, Some(id)) => {
                let star = dice.below(2) == 0;
                assert!(self.store.set_saved(id, star, &self.clock).unwrap());
            }
            (50..65, Some(id)) => {
                let title = match dice.below(4) {
                    0 => None,
                    n => Some(format!("title {n}")),
                };
                assert!(self.store.set_title(id, title, &self.clock).unwrap());
            }
            (65..78, Some(id)) => {
                assert!(self.store.hide_item(id, &self.clock).unwrap());
                self.hidden.push(id);
            }
            (78..90, _) => {
                if let Some(id) = dice.pick(&self.hidden) {
                    // Another device may have erased it for good meanwhile.
                    self.store.restore_item(id).unwrap();
                    self.hidden.retain(|hidden| *hidden != id);
                }
            }
            (90..95, Some(id)) => {
                assert_eq!(
                    self.store.erase_item(id, &self.clock).unwrap().unfinished,
                    None
                );
            }
            _ => {
                let cutoff = self.clock.now_unix_ms() - dice.below(2 * UNDO_MS);
                let report = self.store.erase_hidden_older_than(cutoff, &self.clock);
                assert_eq!(report.unwrap().unfinished, None);
            }
        }
    }
}

/// Delivers one batch, as a pull or a push. Returns whether there was anything to say.
fn deliver(
    devices: &mut [Device],
    from: usize,
    to: usize,
    by: usize,
    limit: usize,
    cut: bool,
) -> bool {
    let after = devices[to].heard[from][by];
    let reader = devices[to].id.as_str().to_owned();
    let batch = collect_outgoing_batch(&devices[from].store, after, Some(&reader), limit).unwrap();
    let ops = decode_ops_json(&batch.ops_json).unwrap();
    let target = &mut devices[to];
    apply_received_batch(
        &mut target.store,
        &ops,
        &batch.inline_blobs,
        &batch.inline_thumbs,
        &target.clock,
    )
    .unwrap();
    // A connection cut here means the same batch comes again.
    if !cut {
        target.heard[from][by] = batch.next_seq;
    }
    batch.next_seq > after
}

fn run(seed: u64) {
    let mut dice = Dice::new(seed);
    let mut devices: Vec<Device> = (0..3).map(|n| Device::new(n, &mut dice)).collect();
    let mut history = Device::new(3, &mut dice);
    history.clock.set(START_MS - 1_000_000);
    for n in 0..5 {
        history.clock.advance(1_000);
        history.copy(&format!("text {n}"));
    }
    for device in &mut devices[..2] {
        device.import(&history);
    }
    let two_of = |dice: &mut Dice| {
        let from = dice.pick(&[0, 1, 2]).unwrap();
        (from, (from + dice.pick(&[1, 2]).unwrap()) % DEVICES)
    };
    for _ in 0..120 {
        let pause = if dice.below(12) == 0 {
            UNDO_MS + 1
        } else {
            1 + dice.below(4_000)
        };
        for device in &devices {
            device.clock.advance(pause);
        }
        if dice.below(2) == 0 {
            let who = dice.pick(&[0, 1, 2]).unwrap();
            devices[who].act(&mut dice);
        } else {
            let (from, to) = two_of(&mut dice);
            let by = dice.pick(&[0, 1]).unwrap();
            let limit = dice.pick(&[1, 2, 5, 64]).unwrap();
            let cut = dice.below(5) == 0;
            deliver(&mut devices, from, to, by, limit, cut);
        }
    }

    // Every delete is settled one way or the other, and everyone hears everything.
    for device in &mut devices {
        for id in std::mem::take(&mut device.hidden) {
            if dice.below(2) == 0 {
                device.store.restore_item(id).unwrap();
            }
        }
        let report = device
            .store
            .erase_hidden_older_than(u64::MAX, &device.clock);
        assert_eq!(report.unwrap().unfinished, None);
    }
    let mut talking = true;
    while talking {
        talking = false;
        for from in 0..DEVICES {
            for to in (0..DEVICES).filter(|to| *to != from) {
                for by in 0..2 {
                    talking |= deliver(&mut devices, from, to, by, 64, false);
                }
            }
        }
    }

    // Old clips that nobody used or starred since the import stay where they were imported.
    let told: HashSet<ItemId> = devices
        .iter()
        .flat_map(|device| device.store.sync_ops_since(0, 10_000).unwrap())
        .map(|(_, op)| op.item_id)
        .collect();
    let summary = |device: &Device| -> Vec<(ItemId, String, Option<String>, bool, u64)> {
        for item in device.shown() {
            let hash = item.representations[0].blob_hash;
            assert!(
                device.store.has_stored_blob(hash).unwrap(),
                "seed {seed}: {item:?}"
            );
        }
        let line = |i: ClipItem| (i.id, i.preview_text, i.title, i.is_saved, i.updated_at_ms);
        let clips = device.shown().into_iter();
        clips
            .filter(|clip| told.contains(&clip.id))
            .map(line)
            .collect()
    };
    let first = summary(&devices[0]);
    for device in &devices[1..] {
        assert_eq!(first, summary(device), "seed {seed}, {}", device.id);
    }
}

fn run_chain(seed: u64) {
    let mut dice = Dice::new(seed);
    let mut devices: Vec<Device> = (0..3).map(|n| Device::new(n, &mut dice)).collect();
    let mut history = Device::new(3, &mut dice);
    history.clock.set(START_MS - 1_000_000);
    for n in 0..4 {
        history.clock.advance(1_000);
        history.copy(&format!("backfill {n}"));
    }
    devices[0].import(&history);
    {
        let dev0 = &mut devices[0];
        assert_eq!(
            dev0.store
                .backfill_sync_ops(&dev0.clock, None, false)
                .unwrap()
                .queued,
            4
        );
    }

    // Strictly chain topology: 0 <-> 1 and 1 <-> 2. Device 0 and Device 2 NEVER talk directly.
    let chain_edges: [(usize, usize); 4] = [(0, 1), (1, 0), (1, 2), (2, 1)];
    for _ in 0..120 {
        let pause = if dice.below(12) == 0 {
            UNDO_MS + 1
        } else {
            1 + dice.below(4_000)
        };
        for device in &devices {
            device.clock.advance(pause);
        }
        if dice.below(2) == 0 {
            let who = dice.pick(&[0, 1, 2]).unwrap();
            devices[who].act(&mut dice);
        } else {
            let (from, to) = dice.pick(&chain_edges).unwrap();
            let by = dice.pick(&[0, 1]).unwrap();
            let limit = dice.pick(&[1, 2, 5, 64]).unwrap();
            let cut = dice.below(5) == 0;
            deliver(&mut devices, from, to, by, limit, cut);
        }
    }

    for device in &mut devices {
        for id in std::mem::take(&mut device.hidden) {
            if dice.below(2) == 0 {
                device.store.restore_item(id).unwrap();
            }
        }
        let report = device
            .store
            .erase_hidden_older_than(u64::MAX, &device.clock);
        assert_eq!(report.unwrap().unfinished, None);
    }
    let mut talking = true;
    while talking {
        talking = false;
        for (from, to) in chain_edges {
            for by in 0..2 {
                talking |= deliver(&mut devices, from, to, by, 64, false);
            }
        }
    }

    let summary = |device: &Device| -> Vec<(ItemId, String, Option<String>, bool, u64)> {
        for item in device.shown() {
            let hash = item.representations[0].blob_hash;
            assert!(
                device.store.has_stored_blob(hash).unwrap(),
                "chain seed {seed}: {item:?}"
            );
        }
        device
            .shown()
            .into_iter()
            .map(|i| (i.id, i.preview_text, i.title, i.is_saved, i.updated_at_ms))
            .collect()
    };
    let first = summary(&devices[0]);
    for device in &devices[1..] {
        assert_eq!(first, summary(device), "chain seed {seed}, {}", device.id);
    }
}

#[test]
fn three_devices_agree_whatever_happened_in_whatever_order() {
    std::thread::scope(|scope| {
        for lane in 0..8 {
            scope.spawn(move || (0..40).for_each(|n| run(n * 8 + lane)));
        }
    });
}

#[test]
fn three_devices_converge_through_chain_relay_only() {
    // Deterministic scenario covering copies, backfill, stars, titles, uses, hide/restore, erase.
    let mut dice = Dice::new(42);
    let mut devices: Vec<Device> = (0..3).map(|n| Device::new(n, &mut dice)).collect();
    let mut history = Device::new(3, &mut dice);
    history.clock.set(START_MS - 1_000_000);
    history.copy("legacy history clip");
    devices[0].import(&history);
    {
        let dev0 = &mut devices[0];
        assert_eq!(
            dev0.store
                .backfill_sync_ops(&dev0.clock, None, false)
                .unwrap()
                .queued,
            1
        );
    }

    let flush_chain = |devices: &mut [Device]| {
        let mut talking = true;
        while talking {
            talking = false;
            for (from, to) in [(0, 1), (1, 0), (1, 2), (2, 1)] {
                talking |= deliver(devices, from, to, 0, 64, false);
            }
        }
    };

    devices[0].copy("from zero");
    devices[2].copy("from two");
    let zero_id = devices[0].shown()[0].id;
    let two_id = devices[2].shown()[0].id;
    let legacy_id = history.shown()[0].id;

    // Initial relay through device 1 only.
    flush_chain(&mut devices);
    assert_eq!(devices[0].shown().len(), 3);
    assert_eq!(devices[2].shown().len(), 3);

    // Concurrent edits across 0, 1, 2: stars, titles (set and clear), uses, hide/restore, erase.
    {
        let dev0 = &mut devices[0];
        dev0.clock.advance(5_000);
        assert!(
            dev0.store
                .set_title(legacy_id, Some("Legacy Renamed".into()), &dev0.clock)
                .unwrap()
        );
    }
    {
        let dev2 = &mut devices[2];
        assert!(dev2.store.set_saved(legacy_id, true, &dev2.clock).unwrap());
    }
    {
        let dev1 = &mut devices[1];
        dev1.clock.advance(2_000);
        assert!(dev1.store.hide_item(zero_id, &dev1.clock).unwrap());
        assert!(dev1.store.restore_item(zero_id).unwrap());
        assert!(
            dev1.store
                .set_title(zero_id, Some("Cleared Soon".into()), &dev1.clock)
                .unwrap()
        );
        dev1.clock.advance(2_000);
        assert!(dev1.store.set_title(zero_id, None, &dev1.clock).unwrap());
    }
    {
        let dev0 = &mut devices[0];
        dev0.clock.advance(5_000);
        assert!(dev0.store.mark_used(legacy_id, &dev0.clock).unwrap());
    }
    {
        let dev2 = &mut devices[2];
        assert_eq!(
            dev2.store.erase_item(two_id, &dev2.clock).unwrap().erased,
            1
        );
    }

    flush_chain(&mut devices);

    for device in &devices {
        let shown = device.shown();
        assert_eq!(shown.len(), 2, "{}", device.id);
        assert_eq!(shown[0].id, legacy_id, "{}", device.id);
        assert_eq!(shown[0].title.as_deref(), Some("Legacy Renamed"));
        assert!(shown[0].is_saved);
        assert_eq!(shown[1].id, zero_id, "{}", device.id);
        assert_eq!(shown[1].title, None);
        assert!(device.store.get_item(two_id).unwrap().is_none());
    }

    // Randomized chain-only stress across seeds.
    std::thread::scope(|scope| {
        for lane in 0..4 {
            scope.spawn(move || (0..10).for_each(|n| run_chain(10_000 + n * 4 + lane)));
        }
    });
}
