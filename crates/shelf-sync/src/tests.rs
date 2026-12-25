//! Two or three real nodes on loopback, with clips made by real ingest.

use std::fs;
use std::io::{Cursor, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use shelf_core::{Clock, FakeClock, PrivacyPolicy, SystemClock, agent_source_app, hash_bytes};
use shelf_protocol::{
    ClipItem, ContentHash, DeviceId, FetchState, ItemDetails, ItemId, ItemPresence, SyncOpKind,
};
use shelf_store::{
    DedupeMode, IngestOptions, IngestOutcome, IngestSourceApp, RawRepresentation, ShelfStore,
    StoreConfig, ingest_clipboard_items,
};
use tokio::sync::Notify;

use crate::budget::Limits;
use crate::endpoint::{EndpointOptions, bind_sovereign_endpoint};
use crate::engine::{apply_received_batch, collect_outgoing_batch, decode_ops_json};
use crate::wire::{
    EAGER_TEXT_MAX_BYTES, FETCH_CHUNK_BYTES, FetchAnswer, FetchRequest, InlineBlob,
    MAX_FRAME_BYTES, SyncFrame, read_frame, write_frame,
};
use crate::*;

const MIB: usize = 1024 * 1024;

struct Machine {
    dir: tempfile::TempDir,
    device: DeviceId,
    node: SyncNode,
}

impl Machine {
    async fn start(name: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let device = device_id_for_data_dir(dir.path()).unwrap();
        let node = Self::node(dir.path(), &device, name).await;
        Self { dir, device, node }
    }

    async fn node(dir: &Path, device: &DeviceId, name: &str) -> SyncNode {
        SyncNode::start(SyncNodeConfig::loopback(
            dir.to_path_buf(),
            device.clone(),
            name,
        ))
        .await
        .unwrap()
    }

    fn store(&self) -> ShelfStore {
        ShelfStore::open(
            &StoreConfig::new(self.dir.path().to_path_buf()),
            self.device.clone(),
        )
        .unwrap()
    }

    fn item(&self, id: ItemId) -> ClipItem {
        self.store().get_item(id).unwrap().unwrap()
    }

    fn id(&self) -> String {
        self.node.endpoint_id().to_string()
    }

    fn request(&self, other: &Self) {
        let ticket = other.node.pairing_ticket(None, &[]).unwrap();
        let own = self.node.endpoint_id();
        request_pairing(&self.store(), own, &ticket, None, "cli", &SystemClock).unwrap();
    }

    fn approve(&self, other: &Self) {
        assert!(
            self.store()
                .approve_peer(&other.id(), "person", &SystemClock)
                .unwrap()
        );
    }

    fn capture(&self, reps: &[(&str, &[u8])], app: Option<&str>) -> ItemId {
        let reps = reps
            .iter()
            .map(|(uti, bytes)| RawRepresentation {
                uti: (*uti).to_owned(),
                bytes: bytes.to_vec(),
            })
            .collect();
        let app = app.map(|name| {
            let app = agent_source_app(name);
            IngestSourceApp {
                bundle_id: app.bundle_id,
                name: app.name,
                accent_argb: None,
                icon_png: None,
            }
        });
        let outcome = ingest_clipboard_items(
            &mut self.store(),
            &[reps],
            app.as_ref(),
            &PrivacyPolicy::default(),
            &self.device,
            &SystemClock,
            &IngestOptions::default(),
        )
        .unwrap();
        let IngestOutcome::Stored { item, .. } = outcome else {
            panic!("not stored: {outcome:?}");
        };
        item.id
    }

    fn copy_text(&self, text: &str) -> ItemId {
        self.capture(&[("public.utf8-plain-text", text.as_bytes())], None)
    }

    fn copy_file(&self, path: &Path) -> ItemId {
        let url = format!("file://{}", path.display());
        self.capture(&[("public.file-url", url.as_bytes())], None)
    }

    async fn sync(&self) {
        self.node.sync_now(None).await.unwrap();
    }

    async fn fetch(&self, id: ItemId) -> FetchState {
        let ignore: FetchCallback = Arc::new(|_, _| {});
        self.node.fetch_item(id, &ignore).await
    }

    /// Bytes held in unfinished transfers.
    fn partial_bytes(&self) -> u64 {
        fs::read_dir(self.dir.path().join("partial")).map_or(0, |dir| {
            dir.map(|entry| entry.unwrap().metadata().unwrap().len())
                .sum()
        })
    }
}

async fn paired() -> (Machine, Machine) {
    let (a, b) = (Machine::start("mac").await, Machine::start("linux").await);
    pair(&a, &b);
    (a, b)
}

fn pair(a: &Machine, b: &Machine) {
    a.request(b);
    b.request(a);
    a.approve(b);
    b.approve(a);
}

/// Bytes that do not compress and differ at every offset.
fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut out = vec![0; len];
    blake3::Hasher::new()
        .update(&seed.to_le_bytes())
        .finalize_xof()
        .fill(&mut out);
    out
}

fn write_file(path: &Path, bytes: &[u8]) {
    shelf_store::durable::write_atomic(path, bytes).unwrap();
}

/// Records every update and wakes `at` once `share` of the bytes have arrived.
fn watcher(share: f64) -> (FetchCallback, Arc<Mutex<Vec<FetchState>>>, Arc<Notify>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let at = Arc::new(Notify::new());
    let (log, reached) = (Arc::clone(&seen), Arc::clone(&at));
    let callback: FetchCallback = Arc::new(move |_, state| {
        if let FetchState::Fetching {
            received_bytes,
            total_bytes,
        } = state
            && total_bytes > 0
            && received_bytes as f64 >= total_bytes as f64 * share
        {
            reached.notify_one();
        }
        log.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(state);
    });
    (callback, seen, at)
}

/// Bytes already held when the holder first answered.
fn first_answer(seen: &Mutex<Vec<FetchState>>) -> u64 {
    seen.lock()
        .unwrap()
        .iter()
        .find_map(|state| match state {
            FetchState::Fetching {
                received_bytes,
                total_bytes,
            } if *total_bytes > 0 => Some(*received_bytes),
            _ => None,
        })
        .unwrap()
}

fn failed_with(state: &FetchState, text: &str) -> bool {
    matches!(state, FetchState::Failed { message } if message.contains(text))
}

#[tokio::test]
async fn a_pairing_moves_nothing_until_a_person_approves_it_on_both_machines() {
    let (mac, linux) = (Machine::start("mac").await, Machine::start("linux").await);
    let from_mac = mac.copy_text("from the mac");
    let from_linux = linux.copy_text("from linux");
    mac.request(&linux);
    linux.request(&mac);

    let shown = |m: &Machine| pending_pairings(&m.store(), m.dir.path()).unwrap();
    assert_eq!(shown(&mac)[0].code, shown(&linux)[0].code);
    assert_eq!(mac.node.sync_now(None).await.unwrap(), []);
    assert!(mac.node.sync_now(Some(&linux.id())).await.is_err());

    // Approved on one side only: the other still refuses, and says why.
    mac.approve(&linux);
    let refused = mac.node.sync_now(None).await.unwrap_err();
    assert!(
        matches!(refused, SyncError::NotApproved { .. }),
        "{refused:?}"
    );
    let noted = mac.store().list_sync_peers(false).unwrap();
    assert!(noted[0].last_error.is_some());
    assert_eq!(mac.store().get_item(from_linux).unwrap(), None);
    assert_eq!(linux.store().get_item(from_mac).unwrap(), None);

    linux.approve(&mac);
    mac.sync().await;
    assert!(linux.store().get_item(from_mac).unwrap().is_some());
    assert!(mac.store().get_item(from_linux).unwrap().is_some());
    let noted = mac.store().list_sync_peers(false).unwrap();
    assert_eq!(noted[0].last_error, None);

    // A revoke closes the door again.
    mac.store()
        .revoke_sync_peer(&linux.id(), "cli", &SystemClock)
        .unwrap();
    let refused = linux.node.sync_now(None).await.unwrap_err();
    assert!(
        matches!(refused, SyncError::NotApproved { .. }),
        "{refused:?}"
    );
}

#[tokio::test]
async fn the_first_bytes_are_reported_as_soon_as_they_arrive() {
    let (mac, linux) = paired().await;
    let path = mac.dir.path().join("video.bin");
    write_file(&path, &noise(8 * MIB, 5));
    let id = mac.copy_file(&path);
    mac.sync().await;
    let (watch, seen, _) = watcher(1.0);
    assert_eq!(linux.node.fetch_item(id, &watch).await, FetchState::Done);
    let first = seen.lock().unwrap().iter().find_map(|state| match state {
        FetchState::Fetching { received_bytes, .. } if *received_bytes > 0 => Some(*received_bytes),
        _ => None,
    });
    let chunk = u64::try_from(FETCH_CHUNK_BYTES).unwrap();
    assert!(first.is_some_and(|bytes| bytes <= chunk), "{first:?}");
}

#[tokio::test]
async fn a_40_mib_picture_waits_to_be_asked_for_then_arrives_byte_identical() {
    let (mac, linux) = paired().await;
    let (width, height) = (3840, 3641);
    let pixels = noise((width * height * 3) as usize, 1);
    let mut tiff = Cursor::new(Vec::new());
    image::RgbImage::from_raw(width, height, pixels)
        .unwrap()
        .write_to(&mut tiff, image::ImageFormat::Tiff)
        .unwrap();
    let tiff = tiff.into_inner();
    assert!(tiff.len() >= 40 * MIB);
    let id = mac.capture(&[("public.tiff", &tiff)], None);
    linux.sync().await;

    let item = linux.item(id);
    assert_eq!(
        linux.store().item_presence(&item),
        ItemPresence::Remote {
            missing_bytes: tiff.len() as u64
        }
    );
    let ItemDetails::Image(meta) = &item.details else {
        panic!("not an image");
    };
    let thumb = linux.store().blobs().get_thumb(meta.thumb_hash.unwrap());
    assert!(thumb.unwrap().is_some(), "the thumbnail crosses by itself");

    let (watch, seen, _) = watcher(1.0);
    let started = tokio::time::Instant::now();
    assert_eq!(linux.node.fetch_item(id, &watch).await, FetchState::Done);
    let took = started.elapsed();
    let updates = seen.lock().unwrap().len();
    let limit = usize::try_from(took.as_millis() / 100).unwrap() + 4;
    assert!(updates <= limit, "{updates} updates in {took:?}");

    let store = linux.store();
    assert_eq!(store.item_presence(&item), ItemPresence::Here);
    let hash = item.representations[0].blob_hash;
    assert!(store.content(id, hash).unwrap().unwrap() == tiff);
    assert_eq!(linux.partial_bytes(), 0);
}

/// With small ceilings, so that a small test can meet them.
#[tokio::test]
async fn a_flood_comes_in_parts_and_never_more_than_was_agreed() {
    let (mac, mut linux) = paired().await;
    let limits = Limits {
        clip_bytes: 3 * MIB as u64,
        clip_parts: 10,
        batch_bytes: 6 * MIB as u64,
        pass_bytes: 14 * MIB as u64,
    };
    linux.node.shutdown().await;
    let config = SyncNodeConfig::loopback(linux.dir.path().into(), linux.device.clone(), "linux");
    linux.node = SyncNode::start_with(config, limits).await.unwrap();

    let plain = "a long log line\n".repeat(2 * MIB / 16);
    let html = "<b>bold</b> ".repeat(2 * MIB / 12 + 1);
    let formats = [
        ("public.utf8-plain-text", plain.as_bytes()),
        ("public.html", html.as_bytes()),
    ];
    let greedy = mac.capture(&formats, None);
    let pictures: Vec<ItemId> = (0..20)
        .map(|seed| mac.capture(&[("com.example.data", &noise(MIB - 100, seed))], None))
        .collect();

    let note = || {
        linux.store().list_sync_peers(false).unwrap()[0]
            .last_error
            .clone()
    };
    let here = |id: ItemId| {
        let store = linux.store();
        let item = store.get_item(id).unwrap();
        item.is_some_and(|item| store.item_presence(&item) == ItemPresence::Here)
    };
    linux.sync().await;
    let arrived = pictures.iter().filter(|id| here(**id)).count();
    assert!((8..=16).contains(&arrived), "{arrived} in the first pass");
    assert!(note().unwrap().contains("in parts"), "{:?}", note());
    linux.sync().await;
    linux.sync().await;
    assert!(pictures.iter().all(|id| here(*id)));
    assert_eq!(note(), None);

    // Half of this one is more than a clip gets by itself. It is still there for the asking.
    assert!(!here(greedy));
    assert_eq!(linux.fetch(greedy).await, FetchState::Done);
    assert!(here(greedy));

    // The other direction: what is pushed is counted too, and an honest peer just comes back.
    let more: Vec<ItemId> = (100..120)
        .map(|seed| mac.capture(&[("com.example.data", &noise(MIB - 100, seed))], None))
        .collect();
    let mut refused = 0;
    while let Err(err) = mac.node.sync_now(None).await {
        refused += 1;
        assert!(refused < 5, "{err}");
    }
    assert!(refused > 0);
    assert!(more.iter().all(|id| here(*id)));
}

#[test]
fn ordinary_limits_leave_room_for_what_one_copy_can_hold() {
    let limits = Limits::ORDINARY;
    assert!(limits.clip_bytes >= 2 * EAGER_TEXT_MAX_BYTES);
    let frame = MAX_FRAME_BYTES as u64;
    assert!(
        limits.pass_bytes >= limits.batch_bytes + frame,
        "passes get further"
    );
}

#[tokio::test]
async fn text_of_any_size_and_everything_up_to_1_mib_crosses_by_itself() {
    let (mac, linux) = paired().await;
    let long_text = "a long log line\n".repeat(5 * MIB / 16);
    let text = mac.copy_text(&long_text);
    let burst: Vec<ItemId> = (0..12)
        .map(|seed| mac.capture(&[("com.example.data", &noise(MIB, seed))], None))
        .collect();
    // More in one clip than fits in a batch, or in a frame.
    let parts: Vec<Vec<u8>> = (100..118).map(|seed| noise(MIB, seed)).collect();
    let utis: Vec<String> = (0..18).map(|i| format!("com.example.part{i}")).collect();
    let reps: Vec<(&str, &[u8])> = utis
        .iter()
        .zip(&parts)
        .map(|(uti, bytes)| (uti.as_str(), bytes.as_slice()))
        .collect();
    let wide = mac.capture(&reps, None);
    let large = mac.capture(&[("com.example.data", &noise(MIB + 1, 99))], None);

    // Pushed first, so that linux already has the clips when it pulls the same operations.
    mac.sync().await;
    linux.sync().await;
    let presence = |id| linux.store().item_presence(&linux.item(id));
    for id in burst.into_iter().chain([text, wide]) {
        assert_eq!(presence(id), ItemPresence::Here);
    }
    assert_eq!(
        presence(large),
        ItemPresence::Remote {
            missing_bytes: MIB as u64 + 1
        }
    );
    assert!(
        linux
            .store()
            .sync_ops_for_peer_since(0, Some(mac.device.as_str()), 100)
            .unwrap()
            .is_empty(),
        "received clips are not echoed back to origin"
    );
    let again = mac.node.sync_now(None).await.unwrap();
    assert_eq!(again.len(), 1);
    assert_eq!(again[0].pulled_applied, 0);
    assert_eq!(again[0].pulled_ignored, 0);
}

/// The text is too long to come with the clip, and this machine cannot save it at first.
#[tokio::test]
async fn text_that_could_not_be_saved_is_asked_for_again() {
    let (mac, linux) = paired().await;
    let id = mac.copy_text(&"a long log line\n".repeat(2 * MIB / 16));
    let partial = linux.dir.path().join("partial");
    write_file(&partial, b"in the way");
    let failed = linux.node.sync_now(None).await.unwrap_err();
    assert!(matches!(failed, SyncError::Store(_)), "{failed:?}");
    let note = |m: &Machine| {
        m.store().list_sync_peers(false).unwrap()[0]
            .last_error
            .clone()
    };
    assert!(
        note(&linux).is_some(),
        "a person can see that something is wrong"
    );

    fs::remove_file(&partial).unwrap();
    linux.sync().await;
    assert_eq!(
        linux.store().item_presence(&linux.item(id)),
        ItemPresence::Here
    );
    assert_eq!(note(&linux), None);
}

#[tokio::test]
async fn a_killed_transfer_resumes_after_a_restart_without_starting_over() {
    let (mac, linux) = paired().await;
    let path = mac.dir.path().join("video.mov");
    let content = noise(160 * MIB, 2);
    write_file(&path, &content);
    let id = mac.copy_file(&path);
    linux.sync().await;

    let (watch, _, at) = watcher(0.4);
    let (state, ()) = tokio::join!(linux.node.fetch_item(id, &watch), async {
        at.notified().await;
        mac.node.shutdown().await;
    });
    assert_eq!(state, FetchState::Offline);
    let kept = linux.partial_bytes();
    assert!(kept >= content.len() as u64 * 4 / 10 && kept < content.len() as u64);

    // Both sides come back as new processes, the holder at a new address.
    let Machine { dir, device, node } = mac;
    drop(node);
    let node = Machine::node(dir.path(), &device, "mac").await;
    let mac = Machine { dir, device, node };
    let Machine { dir, device, node } = linux;
    node.shutdown().await;
    let node = Machine::node(dir.path(), &device, "linux").await;
    let linux = Machine { dir, device, node };
    linux.request(&mac);

    let (watch, seen, _) = watcher(1.0);
    assert_eq!(linux.node.fetch_item(id, &watch).await, FetchState::Done);
    assert_eq!(first_answer(&seen), kept);
    let item = linux.item(id);
    let paths = linux.store().local_file_paths(&item);
    assert_eq!(paths, [linux.fetched(id, 0, "video.mov")]);
    assert!(fs::read(&paths[0]).unwrap() == content);
    assert_eq!(linux.store().item_presence(&item), ItemPresence::Here);
    assert_eq!(mac.store().local_file_paths(&mac.item(id)), [path]);
}

impl Machine {
    fn fetched(&self, id: ItemId, index: u32, name: &str) -> PathBuf {
        self.dir
            .path()
            .join(format!("files/{id}/{index}"))
            .join(name)
    }
}

/// Someone who starts to connect and never finishes must not keep a place for long.
#[tokio::test]
async fn a_half_open_connection_gives_its_place_back() {
    let linux = Machine::start("linux").await;
    let stranger = tempfile::tempdir().unwrap();
    let key = load_or_create_secret_key(stranger.path()).unwrap();
    let dialler = bind_sovereign_endpoint(EndpointOptions::loopback(key))
        .await
        .unwrap();
    // Passes on what is said to linux and swallows every answer.
    let one_way = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let outward = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let to = ("127.0.0.1", linux.node.bound_port());
    let door = one_way.local_addr().unwrap();
    let relay = async {
        let mut packet = vec![0; 2048];
        loop {
            let (len, _) = one_way.recv_from(&mut packet).await.unwrap();
            outward.send_to(&packet[..len], to).await.unwrap();
        }
    };
    let addr = ticket::endpoint_addr_from_parts(linux.node.endpoint_id(), &[door], None).unwrap();
    let taken = async {
        while linux.node.inbound_connections() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::select! {
        _ = dialler.connect(addr, ALPN_SHELF_SYNC) => panic!("got through"),
        () = relay => {}
        () = taken => {}
    }
    let started = tokio::time::Instant::now();
    while linux.node.inbound_connections() > 0 {
        assert!(started.elapsed() < Duration::from_secs(8), "still held");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn cancelling_stops_the_sender_and_keeps_the_bytes() {
    let (mac, linux) = paired().await;
    let path = mac.dir.path().join("video.mov");
    write_file(&path, &noise(160 * MIB, 3));
    let id = mac.copy_file(&path);
    linux.sync().await;
    let baseline_conns = mac.node.inbound_connections();

    let (watch, _, at) = watcher(0.2);
    tokio::select! {
        state = linux.node.fetch_item(id, &watch) => panic!("finished as {state:?}"),
        () = at.notified() => {}
    }
    let cancelled = tokio::time::Instant::now();
    while mac.node.inbound_connections() > baseline_conns {
        assert!(
            cancelled.elapsed() < Duration::from_secs(1),
            "still sending"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let kept = linux.partial_bytes();
    assert!(kept >= 32 * MIB as u64);

    let (watch, seen, _) = watcher(1.0);
    assert_eq!(linux.node.fetch_item(id, &watch).await, FetchState::Done);
    assert!(first_answer(&seen) >= kept);
}

#[tokio::test]
async fn deleting_or_editing_at_the_source_mid_way_stops_the_transfer() {
    let (mac, linux) = paired().await;
    let path = mac.dir.path().join("video.mov");
    write_file(&path, &noise(160 * MIB, 4));
    let edited = mac.copy_file(&path);
    let other = mac.dir.path().join("other.mov");
    write_file(&other, &noise(160 * MIB, 5));
    let deleted = mac.copy_file(&other);
    linux.sync().await;

    let (watch, _, at) = watcher(0.2);
    let (state, ()) = tokio::join!(linux.node.fetch_item(edited, &watch), async {
        at.notified().await;
        edit_in_place(&path);
    });
    assert_eq!(state, FetchState::Changed);

    let (watch, _, at) = watcher(0.2);
    let (state, ()) = tokio::join!(linux.node.fetch_item(deleted, &watch), async {
        at.notified().await;
        assert_eq!(
            mac.store()
                .erase_item(deleted, &SystemClock)
                .unwrap()
                .erased,
            1
        );
    });
    assert_eq!(state, FetchState::Gone);
    assert_eq!(linux.partial_bytes(), 0, "neither can ever be completed");
}

#[expect(
    clippy::disallowed_methods,
    reason = "the test needs a non-atomic edit of the original file"
)]
fn edit_in_place(path: &Path) {
    let mut file = fs::OpenOptions::new().write(true).open(path).unwrap();
    file.seek(SeekFrom::Start(7)).unwrap();
    file.write_all(b"edited").unwrap();
}

#[tokio::test]
async fn a_copied_file_is_sent_only_if_it_is_still_the_file_that_was_copied() {
    let (mac, linux) = paired().await;
    let home = mac.dir.path().join("home");
    let file = |name: &str| {
        let path = home.join(name);
        write_file(&path, format!("contents of {name}").as_bytes());
        path
    };
    let secret = file("secret");
    let (kept, moved, edited, swapped) = (
        file("kept.txt"),
        file("moved"),
        file("edited"),
        file("swapped"),
    );
    let folder = home.join("folder");
    fs::create_dir(&folder).unwrap();

    let [kept_id, moved_id, edited_id, swapped_id, folder_id] =
        [&kept, &moved, &edited, &swapped, &folder].map(|path| mac.copy_file(path));
    let secret_url = format!("file://{}", secret.display());
    let by_agent = mac.capture(&[("public.file-url", secret_url.as_bytes())], Some("codex"));

    write_file(&home.join("elsewhere"), b"contents of moved");
    fs::remove_file(&moved).unwrap();
    edit_in_place(&edited);
    fs::remove_file(&swapped).unwrap();
    std::os::unix::fs::symlink(&secret, &swapped).unwrap();
    linux.sync().await;

    assert_eq!(linux.fetch(kept_id).await, FetchState::Done);
    let copy = linux.fetched(kept_id, 0, "kept.txt");
    assert_eq!(fs::read(&copy).unwrap(), b"contents of kept.txt");
    use std::os::unix::fs::PermissionsExt;
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&copy), 0o600);
    assert_eq!(mode(copy.parent().unwrap()), 0o700);

    assert_eq!(linux.fetch(moved_id).await, FetchState::Gone);
    assert_eq!(linux.fetch(edited_id).await, FetchState::Changed);
    assert_eq!(linux.fetch(swapped_id).await, FetchState::Changed);
    let state = linux.fetch(folder_id).await;
    assert!(failed_with(&state, "Folders can't be fetched yet"));
    let state = linux.fetch(by_agent).await;
    assert!(failed_with(&state, "added by an agent"), "{state:?}");
}

/// A paired machine can rewrite the clip's row through sync, or invent a clip that claims to come
/// from here. Neither may turn into reading a file nobody copied.
#[tokio::test]
async fn a_peer_cannot_choose_which_file_is_read() {
    use shelf_protocol::{Hlc, SyncOp, SyncOpKind};
    let (mac, linux) = paired().await;
    let copied = mac.dir.path().join("copied");
    let secret = mac.dir.path().join("secret");
    write_file(&copied, b"harmless!");
    write_file(&secret, b"key stuff");
    let real = mac.copy_file(&copied);
    linux.sync().await;

    let mut rewritten = linux.item(real);
    let ItemDetails::File(meta) = &mut rewritten.details else {
        panic!("not a file");
    };
    let path = secret.display().to_string();
    let meta_now = fs::metadata(&secret).unwrap();
    meta.entries[0].path = path;
    meta.entries[0].byte_size = Some(meta_now.len());
    meta.entries[0].modified_at_ms = None;
    let mut invented = rewritten.clone();
    let now = SystemClock.now_unix_ms();
    invented.id = ItemId::from_unix_ms(now, [9; 10]);
    let ops: Vec<(i64, SyncOp)> = [rewritten, invented.clone()]
        .into_iter()
        .map(|item| SyncOp {
            op_id: ItemId::from_unix_ms(now, [item.id.0[15]; 10]),
            hlc: Hlc::new(now + 1000, 0, linux.device.clone()),
            item_id: item.id,
            kind: SyncOpKind::InsertItem {
                item: Box::new(item),
            },
        })
        .map(|op| (1, op))
        .collect();
    for machine in [&mac, &linux] {
        machine
            .store()
            .apply_remote_sync_ops_batch(&ops, &[], &SystemClock)
            .unwrap();
    }

    assert_eq!(linux.fetch(invented.id).await, FetchState::Gone);
    assert_eq!(linux.fetch(real).await, FetchState::Done);
    let paths = linux.store().local_file_paths(&linux.item(real));
    assert_eq!(paths.len(), 1);
    assert_eq!(fs::read(&paths[0]).unwrap(), b"harmless!");
}

#[tokio::test]
async fn gone_from_one_device_is_not_gone_while_another_is_away() {
    let (mac, linux) = paired().await;
    let phone = Machine::start("phone").await;
    pair(&phone, &linux);
    let bytes = noise(2 * MIB, 6);
    let id = mac.capture(&[("com.example.data", &bytes)], None);
    linux.sync().await;

    // The phone never had the clip. The mac has it, and answers.
    let elsewhere = linux.fetch(id).await;
    assert_eq!(elsewhere, FetchState::Done);

    let id = mac.capture(&[("com.example.data", &noise(2 * MIB, 7))], None);
    linux.sync().await;
    // The phone holds the clip too, but away. The mac deleted it, and answers.
    phone.node.shutdown().await;
    assert_eq!(mac.store().erase_item(id, &SystemClock).unwrap().erased, 1);
    assert_eq!(linux.fetch(id).await, FetchState::Offline);

    linux
        .store()
        .revoke_sync_peer(&phone.id(), "cli", &SystemClock)
        .unwrap();
    assert_eq!(linux.fetch(id).await, FetchState::Gone);
    mac.node.shutdown().await;
    assert_eq!(linux.fetch(id).await, FetchState::Offline);
}

/// Content captured here and lost here is not on a device that is away: it is here or nowhere.
#[tokio::test]
async fn what_this_device_lost_comes_back_from_another_or_is_gone() {
    let (mac, linux) = paired().await;
    let ids = [8, 9].map(|n| {
        let bytes = noise(2 * MIB, n);
        (mac.capture(&[("com.example.data", &bytes)], None), bytes)
    });
    linux.sync().await;
    assert_eq!(linux.fetch(ids[0].0).await, FetchState::Done);
    for (id, bytes) in &ids {
        let path = mac.store().blobs().blob_path(hash_bytes(bytes));
        fs::remove_file(path).unwrap();
        let item = mac.item(*id);
        let missing_bytes = bytes.len() as u64;
        let presence = mac.store().item_presence(&item);
        assert_eq!(presence, ItemPresence::Remote { missing_bytes });
    }
    assert_eq!(mac.fetch(ids[0].0).await, FetchState::Done);
    assert_eq!(mac.fetch(ids[1].0).await, FetchState::Gone);

    // The folder itself is still here. Only the note of where it is was lost.
    let folder = mac.copy_file(mac.dir.path());
    let hash = mac.item(folder).representations[0].blob_hash;
    mac.store().drop_stored_blob_for_test(hash).unwrap();
    assert_eq!(mac.fetch(folder).await, FetchState::Gone);
}

/// Two clips can hold the same picture, one of them kept to this device.
#[test]
fn a_preview_is_sent_only_with_a_clip_that_has_it() {
    let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let [mut lost, mut mac] = [&dirs[0], &dirs[1]].map(|dir| {
        let config = StoreConfig::new(dir.path().to_path_buf());
        ShelfStore::open(&config, DeviceId::new("mac")).unwrap()
    });
    let mut png = Cursor::new(Vec::new());
    image::RgbImage::new(40, 30)
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
    let copied = [vec![RawRepresentation {
        uti: "public.png".into(),
        bytes: png.into_inner(),
    }]];
    let clock = FakeClock::new(1_766_586_000_000);
    let capture = |store: &mut ShelfStore, force_local_only| {
        let options = IngestOptions {
            force_local_only,
            ..Default::default()
        };
        let (policy, device) = (PrivacyPolicy::default(), DeviceId::new("mac"));
        clock.advance(1);
        let stored =
            ingest_clipboard_items(store, &copied, None, &policy, &device, &clock, &options);
        let IngestOutcome::Stored { item, .. } = stored.unwrap() else {
            panic!("not stored");
        };
        *item
    };
    let item = capture(&mut lost, false);
    assert!(item.details.thumb_hash().is_some());
    let sent = |store: &ShelfStore| {
        let batch = collect_outgoing_batch(store, 0, None, 10).unwrap();
        (batch.ops_json.len(), batch.inline_thumbs.len())
    };
    assert_eq!(sent(&lost), (1, 1));
    // The same clip on a store that lost its files.
    mac.insert_batch(&[item], &[], DedupeMode::PreserveHistory, &clock, true)
        .unwrap();
    capture(&mut mac, true);
    assert_eq!(sent(&mac), (1, 0));
}

#[test]
fn a_picture_that_is_not_one_is_left_out_and_its_clip_still_comes() {
    let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let [mut mac, mut linux] = [("mac", &dirs[0]), ("linux", &dirs[1])].map(|(name, dir)| {
        let config = StoreConfig::new(dir.path().to_path_buf());
        ShelfStore::open(&config, DeviceId::new(name)).unwrap()
    });
    let mut icon = Cursor::new(Vec::new());
    image::RgbImage::new(4, 4)
        .write_to(&mut icon, image::ImageFormat::Png)
        .unwrap();
    let app = IngestSourceApp {
        bundle_id: "org.app".into(),
        name: "App".into(),
        accent_argb: None,
        icon_png: Some(icon.into_inner()),
    };
    let copied = [vec![RawRepresentation {
        uti: "public.utf8-plain-text".into(),
        bytes: b"words".to_vec(),
    }]];
    ingest_clipboard_items(
        &mut mac,
        &copied,
        Some(&app),
        &PrivacyPolicy::default(),
        &DeviceId::new("mac"),
        &SystemClock,
        &IngestOptions::default(),
    )
    .unwrap();

    let mut batch = collect_outgoing_batch(&mac, 0, None, 10).unwrap();
    let mut ops = decode_ops_json(&batch.ops_json).unwrap();
    let junk = noise(MIB, 1);
    let hash = hash_bytes(&junk);
    if let SyncOpKind::InsertItem { item } = &mut ops[0].1.kind {
        item.source_app.as_mut().unwrap().icon_hash = Some(hash);
    }
    batch.inline_thumbs = vec![InlineBlob { hash, bytes: junk }];
    apply_received_batch(
        &mut linux,
        &ops,
        &batch.inline_blobs,
        &batch.inline_thumbs,
        &SystemClock,
    )
    .unwrap();
    let item = linux.get_item(ops[0].1.item_id).unwrap().unwrap();
    assert_eq!(linux.item_presence(&item), ItemPresence::Here);
    assert_eq!(item.source_app.unwrap().icon_hash, None);
    assert_eq!(linux.blobs().get_thumb(hash).unwrap(), None);
}

#[tokio::test]
async fn deletes_cross_and_deleted_content_does_not() {
    let (mac, linux) = paired().await;
    let never_sent = mac.copy_text("deleted before linux ever synced");
    assert_eq!(
        mac.store()
            .erase_item(never_sent, &SystemClock)
            .unwrap()
            .erased,
        1
    );
    let undone = mac.copy_text("deleted, then undone");
    let both = mac.copy_text("deleted after both have it");
    assert!(mac.store().hide_item(undone, &SystemClock).unwrap());
    linux.sync().await;
    assert_eq!(linux.store().get_item(never_sent).unwrap(), None);
    assert_eq!(linux.store().get_item(undone).unwrap(), None);
    let text = hash_bytes(b"deleted before linux ever synced");
    assert!(!linux.store().has_stored_blob(text).unwrap());

    // Undo: the clip that was held back now crosses, and so does what came after it.
    assert!(mac.store().restore_item(undone).unwrap());
    linux.sync().await;
    assert!(linux.store().get_item(undone).unwrap().is_some());
    assert!(linux.store().get_item(both).unwrap().is_some());

    // Deleted on the machine that received it: the one that made it hears about it.
    assert_eq!(
        linux.store().erase_item(both, &SystemClock).unwrap().erased,
        1
    );
    linux.sync().await;
    assert_eq!(mac.store().get_item(both).unwrap(), None);
    let text = hash_bytes(b"deleted after both have it");
    assert!(!mac.store().has_stored_blob(text).unwrap());

    // A device paired later learns nothing of what was deleted.
    let phone = Machine::start("phone").await;
    pair(&phone, &mac);
    phone.sync().await;
    assert!(phone.store().get_item(undone).unwrap().is_some());
    assert_eq!(phone.store().get_item(both).unwrap(), None);
    assert_eq!(phone.store().get_item(never_sent).unwrap(), None);
}

#[tokio::test]
async fn deleting_a_clip_removes_the_file_that_was_fetched_for_it() {
    let (mac, linux) = paired().await;
    let path = mac.dir.path().join("report.pdf");
    write_file(&path, b"quarterly numbers");
    let id = mac.copy_file(&path);
    linux.sync().await;
    assert_eq!(linux.fetch(id).await, FetchState::Done);
    let copy = linux.fetched(id, 0, "report.pdf");
    assert!(copy.exists());
    assert_eq!(mac.store().erase_item(id, &SystemClock).unwrap().erased, 1);
    linux.sync().await;
    assert!(!copy.exists());
    assert!(path.exists(), "never the original");
}

/// What a lying holder sends after `HelloAck`, when asked for a 2 MiB clip.
#[derive(Clone, Copy, Debug)]
enum Lie {
    WrongSize,
    WrongContent,
    MoreThanItSaid,
    HugeChunk,
    EndsEarly,
    LessThanBefore,
}

#[tokio::test]
async fn a_peer_that_lies_leaves_nothing_behind() {
    let (mac, linux) = paired().await;
    let bytes = noise(2 * MIB, 8);
    let id = mac.capture(&[("com.example.data", &bytes)], None);
    linux.sync().await;
    let liar = impersonate(&mac, &linux).await;

    let hash = linux.item(id).representations[0].blob_hash;
    for lie in [
        Lie::WrongSize,
        Lie::WrongContent,
        Lie::MoreThanItSaid,
        Lie::HugeChunk,
        Lie::EndsEarly,
    ] {
        let (state, ()) = tokio::join!(linux.fetch(id), tell(&liar, lie, hash));
        assert!(failed_with(&state, "not this clip"), "{lie:?}: {state:?}");
        assert!(!linux.store().has_stored_blob(hash).unwrap(), "{lie:?}");
        assert_eq!(linux.partial_bytes(), 0, "{lie:?}");
    }
}

/// Sizes come from the other machine too, so none of them may be trusted in a sum.
#[tokio::test]
async fn sizes_that_make_no_sense_are_turned_down() {
    use shelf_protocol::{Hlc, SyncOp, SyncOpKind};
    use shelf_store::{ContentPart, PartialAccess};
    let (mac, linux) = paired().await;
    // Not there when it was copied, so its size is not known.
    let unsized_file = mac.copy_file(&mac.dir.path().join("vanished"));
    let two = [mac.dir.path().join("a"), mac.dir.path().join("b")];
    let huge = mac.copy_file(&two[0]);
    linux.sync().await;

    let mut item = linux.item(huge);
    let ItemDetails::File(meta) = &mut item.details else {
        panic!("not a file");
    };
    meta.entries[0].byte_size = Some(u64::MAX);
    meta.entries.push(meta.entries[0].clone());
    let now = SystemClock.now_unix_ms();
    item.id = ItemId::from_unix_ms(now, [3; 10]);
    let huge = item.id;
    let op = SyncOp {
        op_id: ItemId::from_unix_ms(now, [4; 10]),
        hlc: Hlc::new(now, 0, mac.device.clone()),
        item_id: huge,
        kind: SyncOpKind::InsertItem {
            item: Box::new(item),
        },
    };
    linux
        .store()
        .apply_remote_sync_op(&op, &SystemClock)
        .unwrap();
    assert_eq!(linux.fetch(huge).await, FetchState::Gone);

    let liar = impersonate(&mac, &linux).await;
    let hash = hash_bytes(b"");
    let (state, ()) = tokio::join!(linux.fetch(unsized_file), tell(&liar, Lie::WrongSize, hash));
    assert!(failed_with(&state, "larger than"), "{state:?}");

    // Less than what an earlier attempt already received.
    let store = linux.store();
    let part = ContentPart::File(0);
    let PartialAccess::Open(partial) = store.open_partial(unsized_file, part).unwrap() else {
        panic!("not opened");
    };
    let mut partial = partial.read().unwrap();
    partial.append(&noise(3 * MIB, 1)).unwrap();
    drop(partial);
    let (state, ()) = tokio::join!(
        linux.fetch(unsized_file),
        tell(&liar, Lie::LessThanBefore, hash)
    );
    assert!(failed_with(&state, "not this clip"), "{state:?}");
    assert_eq!(linux.partial_bytes(), 0);
}

/// Stops `real` and answers for it with the same key, so only what is said is wrong.
async fn impersonate(real: &Machine, to: &Machine) -> iroh::Endpoint {
    real.node.shutdown().await;
    let key = load_or_create_secret_key(real.dir.path()).unwrap();
    let liar = bind_sovereign_endpoint(EndpointOptions::loopback(key))
        .await
        .unwrap();
    let ticket = PairingTicket::new(liar.id(), "mac", vec![liar.bound_sockets()[0]], None).unwrap();
    let own = to.node.endpoint_id();
    request_pairing(&to.store(), own, &ticket, None, "cli", &SystemClock).unwrap();
    assert!(to.store().list_pending_peers().unwrap().is_empty());
    liar
}

async fn tell(liar: &iroh::Endpoint, lie: Lie, hash: ContentHash) {
    let conn = liar.accept().await.unwrap().await.unwrap();
    let (mut send, mut recv) = conn.accept_bi().await.unwrap();
    read_frame(&mut recv, MAX_FRAME_BYTES).await.unwrap();
    let hello = SyncFrame::HelloAck {
        protocol_version: WIRE_PROTOCOL_VERSION,
        device_id: DeviceId::new("mac:liar"),
        latest_seq: 0,
    };
    write_frame(&mut send, &hello).await.unwrap();
    let asked = read_frame(&mut recv, MAX_FRAME_BYTES).await.unwrap();
    let Some(SyncFrame::Fetch(FetchRequest { offset, .. })) = asked else {
        panic!("{asked:?}");
    };
    let offset = if matches!(lie, Lie::LessThanBefore) {
        offset
    } else {
        0
    };
    let real = 2 * MIB as u64;
    let byte_size = if matches!(lie, Lie::WrongSize) {
        1 << 50
    } else {
        real
    };
    let have = SyncFrame::FetchAnswer(FetchAnswer::Have { byte_size, offset });
    write_frame(&mut send, &have).await.unwrap();
    let chunk = vec![7; FETCH_CHUNK_BYTES];
    let (chunks, len) = match lie {
        Lie::WrongSize | Lie::LessThanBefore => (0, 0),
        Lie::WrongContent => (8, FETCH_CHUNK_BYTES),
        Lie::MoreThanItSaid => (9, FETCH_CHUNK_BYTES),
        Lie::HugeChunk => (1, u32::MAX as usize),
        Lie::EndsEarly => (1, FETCH_CHUNK_BYTES),
    };
    // The other side hangs up as soon as it notices, so writes may fail from then on.
    for _ in 0..chunks {
        let len = u32::try_from(len).unwrap();
        drop(write_frame(&mut send, &SyncFrame::Chunk { len }).await);
        drop(send.write_all(&chunk).await);
    }
    drop(write_frame(&mut send, &SyncFrame::End { hash }).await);
    conn.closed().await;
}

#[tokio::test]
async fn a_peer_on_another_version_is_told_so_at_once() {
    let (mac, linux) = paired().await;
    let id = mac.capture(&[("com.example.data", &noise(2 * MIB, 9))], None);
    linux.sync().await;
    let old = impersonate(&mac, &linux).await;

    // Version 1 answers with an error frame and closes at once, which may overtake the frame.
    let answer = async {
        let conn = old.accept().await.unwrap().await.unwrap();
        let (mut send, mut recv) = conn.accept_bi().await.unwrap();
        read_frame(&mut recv, MAX_FRAME_BYTES).await.unwrap();
        let message = "unsupported protocol version 2".to_owned();
        write_frame(&mut send, &SyncFrame::Error { message })
            .await
            .unwrap();
        conn.close(crate::endpoint::APP_ERR_PROTOCOL, b"protocol error");
    };
    let (state, ()) = tokio::join!(linux.fetch(id), answer);
    assert!(failed_with(&state, "Update Shelf on both"), "{state:?}");

    // And the other way round: an old machine dials us.
    let to_linux = linux.node.pairing_ticket(None, &[]).unwrap();
    let addr =
        ticket::endpoint_addr_from_parts(to_linux.endpoint_id, &to_linux.addrs, None).unwrap();
    let conn = old.connect(addr, ALPN_SHELF_SYNC).await.unwrap();
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    let hello = SyncFrame::Hello {
        protocol_version: 1,
        device_id: mac.device.clone(),
    };
    write_frame(&mut send, &hello).await.unwrap();
    let reply = read_frame(&mut recv, MAX_FRAME_BYTES).await.unwrap();
    let Some(SyncFrame::Error { message }) = reply else {
        panic!("expected an explanation, got {reply:?}");
    };
    assert!(message.contains("Update Shelf on both machines"));
}

#[tokio::test]
async fn warm_connection_reuses_single_quic_session_and_syncs_inline_text_fast() {
    let (mac, linux) = paired().await;
    let first = linux.copy_text("warm up clip");
    let reports = linux.node.sync_now(None).await.unwrap();
    assert_eq!(reports[0].pushed_ops, 1);
    assert_eq!(mac.item(first).preview_text, "warm up clip");

    let conn_id = linux
        .node
        .pooled_conn_stable_id(mac.node.endpoint_id())
        .expect("pool should retain the warm connection");

    // Multiple small bidirectional syncs reuse the exact same QUIC connection with zero extra
    // handshakes and deliver inline text without a separate fetch.
    let mut from_linux = Vec::new();
    let mut from_mac = Vec::new();
    for i in 0..5 {
        let l_id = linux.copy_text(&format!("linux inline clip {i}"));
        let m_id = mac.copy_text(&format!("mac inline clip {i}"));
        let reports = linux.node.sync_now(None).await.unwrap();
        assert_eq!(reports[0].pushed_ops, 1);
        assert_eq!(reports[0].pulled_applied, 1);
        assert_eq!(reports[0].inline_blobs_received, 1);
        assert_eq!(
            linux.node.pooled_conn_stable_id(mac.node.endpoint_id()),
            Some(conn_id),
            "sync {i} should reuse the warm QUIC connection"
        );
        from_linux.push(l_id);
        from_mac.push(m_id);
    }

    for id in from_linux {
        assert_eq!(mac.store().item_presence(&mac.item(id)), ItemPresence::Here);
    }
    for id in from_mac {
        assert_eq!(
            linux.store().item_presence(&linux.item(id)),
            ItemPresence::Here
        );
    }
}

#[tokio::test]
async fn warm_connection_recovers_after_peer_restart() {
    let (mac, linux) = paired().await;
    let first = linux.copy_text("before restart");
    linux.sync().await;
    assert_eq!(mac.item(first).preview_text, "before restart");

    let old_conn_id = linux
        .node
        .pooled_conn_stable_id(mac.node.endpoint_id())
        .expect("pool should cache the initial connection");

    // Restart mac on the same data directory (binds a new ephemeral loopback port).
    let Machine { dir, device, node } = mac;
    node.shutdown().await;
    let node = Machine::node(dir.path(), &device, "mac").await;
    let mac = Machine { dir, device, node };
    linux.request(&mac);

    let from_linux = linux.copy_text("after restart from linux");
    let from_mac = mac.copy_text("after restart from mac");
    let reports = linux.node.sync_now(None).await.unwrap();
    assert_eq!(reports[0].pushed_ops, 1);
    assert_eq!(reports[0].pulled_applied, 1);
    assert_eq!(
        mac.item(from_linux).preview_text,
        "after restart from linux"
    );
    assert_eq!(linux.item(from_mac).preview_text, "after restart from mac");

    let new_conn_id = linux
        .node
        .pooled_conn_stable_id(mac.node.endpoint_id())
        .expect("pool should cache the replacement connection");
    assert_ne!(new_conn_id, old_conn_id);
}

#[tokio::test]
async fn revoking_peer_rejects_warm_pooled_connection() {
    let (mac, linux) = paired().await;
    linux.copy_text("initial allowed clip");
    linux.sync().await;
    assert!(
        linux
            .node
            .pooled_conn_stable_id(mac.node.endpoint_id())
            .is_some()
    );

    mac.store()
        .revoke_sync_peer(&linux.id(), "cli", &SystemClock)
        .unwrap();

    linux.copy_text("should be rejected");
    let err = linux.node.sync_now(None).await.unwrap_err();
    assert!(matches!(err, SyncError::NotApproved { .. }), "{err:?}");
    assert_eq!(
        linux.node.pooled_conn_stable_id(mac.node.endpoint_id()),
        None,
        "revoked warm connection must be evicted"
    );
}

#[tokio::test]
async fn progressive_thumbnail_first_sync_for_large_image() {
    let (mac, linux) = paired().await;
    let (width, height) = (1024, 768);
    let pixels = noise((width * height * 3) as usize, 42);
    let mut tiff = Cursor::new(Vec::new());
    image::RgbImage::from_raw(width, height, pixels)
        .unwrap()
        .write_to(&mut tiff, image::ImageFormat::Tiff)
        .unwrap();
    let tiff = tiff.into_inner();
    assert!(tiff.len() as u64 > EAGER_MAX_BYTES);

    let id = mac.capture(&[("public.tiff", &tiff)], None);
    let reports = linux.node.sync_now(None).await.unwrap();
    assert_eq!(reports[0].pulled_applied, 1);
    assert!(
        reports[0].inline_thumbs_received >= 1,
        "expected compact thumbnail inline in first pass: {reports:?}"
    );
    assert_eq!(
        reports[0].inline_blobs_received, 0,
        "full >1 MiB image blob must remain lazy-fetched: {reports:?}"
    );

    let item = linux.item(id);
    assert_eq!(
        linux.store().item_presence(&item),
        ItemPresence::Remote {
            missing_bytes: tiff.len() as u64
        }
    );
    let ItemDetails::Image(meta) = &item.details else {
        panic!("not an image");
    };
    let thumb_hash = meta.thumb_hash.expect("image should carry a thumb_hash");
    assert!(
        linux
            .store()
            .blobs()
            .get_thumb(thumb_hash)
            .unwrap()
            .is_some()
    );

    assert_eq!(linux.fetch(id).await, FetchState::Done);
    assert_eq!(linux.store().item_presence(&item), ItemPresence::Here);
    let hash = item.representations[0].blob_hash;
    assert!(linux.store().content(id, hash).unwrap().unwrap() == tiff);
}
