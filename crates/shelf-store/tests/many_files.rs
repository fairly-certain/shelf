//! A copy of very many files, by a process that may have few files open. That limit is the whole
//! process's, so this test has a process of its own.

use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
use shelf_core::{FakeClock, PrivacyPolicy};
use shelf_protocol::DeviceId;
use shelf_store::{
    IngestOptions, IngestOutcome, RawRepresentation, ShelfStore, StoreConfig,
    ingest_clipboard_items,
};

#[test]
fn a_copy_of_more_files_than_may_be_open_is_stored() {
    const MAY_BE_OPEN: u16 = 256;
    let dir = tempfile::tempdir().unwrap();
    let config = StoreConfig::new(dir.path().to_path_buf());
    let mut store = ShelfStore::open(&config, DeviceId::new("test")).unwrap();
    let limit = Rlimit {
        current: Some(MAY_BE_OPEN.into()),
        ..getrlimit(Resource::Nofile)
    };
    setrlimit(Resource::Nofile, limit).unwrap();

    let count = usize::from(MAY_BE_OPEN) + 50;
    let files: Vec<Vec<RawRepresentation>> = (0..count)
        .map(|i| {
            vec![RawRepresentation {
                uti: "public.file-url".to_owned(),
                bytes: format!("file:///home/ana/{i}.jpeg").into_bytes(),
            }]
        })
        .collect();
    let outcome = ingest_clipboard_items(
        &mut store,
        &files,
        None,
        &PrivacyPolicy::default(),
        &DeviceId::new("test"),
        &FakeClock::new(1),
        &IngestOptions::default(),
    );
    let IngestOutcome::Stored { item, .. } = outcome.unwrap() else {
        panic!("not stored")
    };
    assert_eq!(item.representations.len(), count);
    for rep in &item.representations {
        assert!(store.content(item.id, rep.blob_hash).unwrap().is_some());
    }
}
