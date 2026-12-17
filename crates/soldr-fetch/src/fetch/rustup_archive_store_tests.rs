use super::*;

fn digest(bytes: &[u8]) -> Sha256Hex {
    let raw: [u8; 32] = Sha256::digest(bytes).into();
    Sha256Hex::from_bytes(raw)
}

fn file(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, bytes).unwrap();
    path
}

#[test]
fn an_archive_survives_the_home_deleting_its_copy() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let store = ArchiveStore::new(tmp.path().join("store"), DEFAULT_MAX_BYTES);
    let bytes = b"archive".repeat(100);
    let sha = digest(&bytes);
    let source = file(tmp.path(), "source", &bytes);
    let seed = tmp.path().join("home/downloads").join(sha.to_hex());

    assert_eq!(
        store.restore(&sha, &seed).unwrap(),
        None,
        "empty store misses"
    );
    let verified = VerifiedArchive::verify(source, &sha).unwrap();
    store.insert(&verified).unwrap();
    assert_eq!(
        store.restore(&sha, &seed).unwrap(),
        Some(bytes.len() as u64)
    );
    assert_eq!(std::fs::read(&seed).unwrap(), bytes);

    // rustup deletes the seed; the store still has the archive.
    std::fs::remove_file(&seed).unwrap();
    assert_eq!(
        store.restore(&sha, &seed).unwrap(),
        Some(bytes.len() as u64)
    );
    assert_eq!(std::fs::read(&seed).unwrap(), bytes);
}

#[test]
fn verified_archive_refuses_mismatched_digest() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let source = file(tmp.path(), "source", b"actual bytes");
    let wrong = digest(b"different bytes");
    assert!(VerifiedArchive::verify(source, &wrong).is_err());
}

#[test]
fn an_entry_that_no_longer_matches_its_name_is_deleted_and_misses() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let store = ArchiveStore::new(tmp.path().join("store"), DEFAULT_MAX_BYTES);
    let sha = digest(b"good");
    let verified = VerifiedArchive::verify(file(tmp.path(), "source", b"good"), &sha).unwrap();
    store.insert(&verified).unwrap();
    std::fs::write(store.archive_path(&sha), b"rotted").unwrap();

    let seed = tmp.path().join("seed");
    assert_eq!(store.restore(&sha, &seed).unwrap(), None);
    assert!(!seed.exists());
    assert!(!store.archive_path(&sha).exists());
}

#[test]
fn eviction_removes_the_oldest_archives_down_to_the_bound() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let store = ArchiveStore::new(tmp.path().join("store"), 250);
    let mut names = Vec::new();
    for index in 0u8..4 {
        let bytes = vec![index; 100];
        let sha = digest(&bytes);
        let verified = VerifiedArchive::verify(file(tmp.path(), "source", &bytes), &sha).unwrap();
        store.insert(&verified).unwrap();
        names.push(sha);
        // Distinct modification times on coarse-grained filesystems.
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(store.evict(), 200);
    let kept: Vec<bool> = names
        .iter()
        .map(|sha| store.archive_path(sha).exists())
        .collect();
    assert_eq!(kept, [false, false, true, true]);
    assert_eq!(store.evict(), 0);
}

#[test]
fn only_immutable_channel_manifests_are_kept() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let store = ArchiveStore::new(tmp.path().join("store"), DEFAULT_MAX_BYTES);
    assert_eq!(store.manifest("nightly-2026-08-15"), None);
    store.save_manifest("nightly-2026-08-15", "dated").unwrap();
    store.save_manifest("1.90.0", "version").unwrap();
    store.save_manifest("nightly", "moving").unwrap();
    store
        .save_manifest("nightly-x86_64-unknown-linux-gnu", "moving-host")
        .unwrap();
    assert_eq!(
        store.manifest("nightly-2026-08-15").as_deref(),
        Some("dated")
    );
    assert_eq!(store.manifest("1.90.0").as_deref(), Some("version"));
    assert_eq!(store.manifest("nightly"), None);
    assert_eq!(store.manifest("nightly-x86_64-unknown-linux-gnu"), None);
}

#[test]
fn host_qualified_moving_channels_are_never_immutable() {
    assert!(!ArchiveStore::channel_is_immutable(
        "nightly-x86_64-unknown-linux-gnu"
    ));
    assert!(!ArchiveStore::channel_is_immutable(
        "stable-aarch64-apple-darwin"
    ));
    assert!(!ArchiveStore::channel_is_immutable(
        "beta-x86_64-pc-windows-msvc"
    ));
}

#[test]
fn concurrent_inserts_and_manifest_saves_use_unique_temp_files() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let store = ArchiveStore::new(tmp.path().join("store"), DEFAULT_MAX_BYTES);
    let bytes = b"concurrent-archive-payload".repeat(256);
    let sha = hex(&bytes);
    let source = file(tmp.path(), "source", &bytes);
    let manifest_body = "manifest-version = \"2\"\n".repeat(64);

    let workers: Vec<_> = (0..8)
        .map(|_| {
            let store = store.clone();
            let sha = sha.clone();
            let source = source.clone();
            let manifest_body = manifest_body.clone();
            std::thread::spawn(move || {
                for _ in 0..8 {
                    copy_atomic(&source, &store.archive_path(&sha)).unwrap();
                    store
                        .save_manifest("nightly-2026-11-13", &manifest_body)
                        .unwrap();
                }
            })
        })
        .collect();
    for worker in workers {
        worker.join().unwrap();
    }

    let seed = tmp.path().join("restored");
    assert_eq!(
        store.restore(&sha, &seed).unwrap(),
        Some(bytes.len() as u64)
    );
    assert_eq!(std::fs::read(&seed).unwrap(), bytes);
    assert_eq!(
        store.manifest("nightly-2026-11-13").as_deref(),
        Some(manifest_body.as_str())
    );
    // No lingering `.partial.*` files left behind in archives/ or manifests/.
    for sub in ["archives", "manifests"] {
        for entry in std::fs::read_dir(tmp.path().join("store").join(sub))
            .unwrap()
            .flatten()
        {
            assert!(
                !is_partial_temp(&entry.path()),
                "unexpected lingering temp file: {}",
                entry.path().display()
            );
        }
    }
}
