//! A 300 MiB file crosses without either side holding it in memory. In a binary of its own, because
//! it measures the whole process.

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::io::{Read, Write};
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    use shelf_core::{PrivacyPolicy, SystemClock};
    use shelf_protocol::{DeviceId, FetchState};
    use shelf_store::{
        IngestOptions, IngestOutcome, RawRepresentation, ShelfStore, StoreConfig,
        ingest_clipboard_items,
    };
    use shelf_sync::{
        FetchCallback, SyncNode, SyncNodeConfig, device_id_for_data_dir, request_pairing,
    };

    const MIB: usize = 1024 * 1024;
    const FILE_MIB: usize = 300;
    /// Both nodes, their windows and a chunk or two each.
    const ALLOWED_GROWTH: u64 = 48 * MIB as u64;

    #[expect(clippy::disallowed_methods, reason = "one bounded `ps` per sample")]
    fn resident_bytes() -> u64 {
        let out = std::process::Command::new("ps")
            .args(["-o", "rss=", "-p", &std::process::id().to_string()])
            .output()
            .unwrap();
        let kib: u64 = String::from_utf8(out.stdout)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        kib * 1024
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "writes the test's own large file in pieces"
    )]
    fn generate(path: &Path) {
        let mut file = File::create(path).unwrap();
        let mut noise = blake3::Hasher::new().update(b"flat memory").finalize_xof();
        let mut block = vec![0; MIB];
        for _ in 0..FILE_MIB {
            noise.fill(&mut block);
            file.write_all(&block).unwrap();
        }
    }

    fn digest(path: &Path) -> (blake3::Hash, u64) {
        let mut hasher = blake3::Hasher::new();
        let mut file = File::open(path).unwrap();
        let mut block = vec![0; MIB];
        loop {
            match file.read(&mut block).unwrap() {
                0 => return (hasher.finalize(), hasher.count()),
                n => hasher.update(&block[..n]),
            };
        }
    }

    fn open(dir: &Path, device: &DeviceId) -> ShelfStore {
        ShelfStore::open(&StoreConfig::new(dir.to_path_buf()), device.clone()).unwrap()
    }

    #[tokio::test]
    async fn a_300_mib_file_arrives_byte_identical_with_flat_memory() {
        let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        let devices = dirs
            .each_ref()
            .map(|dir| device_id_for_data_dir(dir.path()).unwrap());
        let start = |i: usize| {
            SyncNode::start(SyncNodeConfig::loopback(
                dirs[i].path().to_path_buf(),
                devices[i].clone(),
                "machine",
            ))
        };
        let nodes = [start(0).await.unwrap(), start(1).await.unwrap()];
        for (me, other) in [(0, 1), (1, 0)] {
            let store = open(dirs[me].path(), &devices[me]);
            let ticket = nodes[other].pairing_ticket(None, &[]).unwrap();
            let own = nodes[me].endpoint_id();
            let peer = request_pairing(&store, own, &ticket, None, "cli", &SystemClock).unwrap();
            store
                .approve_peer(&peer.endpoint_id, "person", &SystemClock)
                .unwrap();
        }

        let original = dirs[0].path().join("big.bin");
        generate(&original);
        let IngestOutcome::Stored { item, .. } = ingest_clipboard_items(
            &mut open(dirs[0].path(), &devices[0]),
            &[vec![RawRepresentation {
                uti: "public.file-url".into(),
                bytes: format!("file://{}", original.display()).into_bytes(),
            }]],
            None,
            &PrivacyPolicy::default(),
            &devices[0],
            &SystemClock,
            &IngestOptions::default(),
        )
        .unwrap() else {
            panic!("not stored");
        };
        nodes[1].sync_now(None).await.unwrap();

        let before = resident_bytes();
        let peak = Arc::new(AtomicU64::new(before));
        let seen = Arc::clone(&peak);
        let sample: FetchCallback = Arc::new(move |_, _| {
            seen.fetch_max(resident_bytes(), Ordering::Relaxed);
        });
        let started = tokio::time::Instant::now();
        let state = nodes[1].fetch_item(item.id, &sample).await;
        let took = started.elapsed();
        assert_eq!(state, FetchState::Done);
        let grew = peak.load(Ordering::Relaxed) - before;
        eprintln!(
            "{FILE_MIB} MiB in {took:?}, memory grew by {:.1} MiB",
            grew as f64 / MIB as f64
        );
        assert!(grew < ALLOWED_GROWTH, "memory grew by {grew} bytes");

        let paths = open(dirs[1].path(), &devices[1]).local_file_paths(&item);
        assert_eq!(digest(&paths[0]), digest(&original));
    }
}
