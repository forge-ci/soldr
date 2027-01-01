use super::*;
use std::time::{Duration, SystemTime};

fn write(path: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

fn same(a: &Path, b: &Path) -> bool {
    crate::platform::fs::identity::same_file(a, b)
}

/// The #4027 shape: the same toolchain in a caller home, a managed home,
/// and twice (bare + triple name) inside the managed home.
#[test]
fn duplicate_toolchains_across_homes_share_one_copy() {
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let store = root.path().join("store");
    let caller = root.path().join("caller");
    let managed = root.path().join("managed");
    let rustc = b"rustc-binary-bytes".repeat(64);
    let dirs = [
        caller.join("toolchains/1.95.0-x86_64-unknown-linux-gnu"),
        managed.join("toolchains/nightly-2026-08-15"),
        managed.join("toolchains/nightly-2026-08-15-x86_64-unknown-linux-gnu"),
    ];
    for dir in &dirs {
        write(&dir.join("bin/rustc"), &rustc);
        write(&dir.join("lib/libstd.rlib"), b"std");
    }

    let first = link_rustup_home(&store, &caller);
    assert_eq!(first.files, 2);
    assert_eq!(first.new_objects, 2);
    assert_eq!(first.deduplicated_files, 0);

    let second = link_rustup_home(&store, &managed);
    assert_eq!(second.files, 4);
    assert_eq!(second.deduplicated_files, 4);
    assert_eq!(second.deduplicated_bytes, 2 * (rustc.len() as u64 + 3));
    assert_eq!(second.skipped_files, 0);

    for dir in &dirs {
        assert_eq!(std::fs::read(dir.join("bin/rustc")).unwrap(), rustc);
    }
    assert!(same(&dirs[0].join("bin/rustc"), &dirs[1].join("bin/rustc")));
    assert!(same(&dirs[1].join("bin/rustc"), &dirs[2].join("bin/rustc")));

    // Idempotent: a second pass changes nothing.
    let again = link_rustup_home(&store, &managed);
    assert_eq!(again.deduplicated_files, 0);
    assert_eq!(again.new_objects, 0);
}

#[test]
fn already_linked_files_skip_hashing_via_inode_precheck() {
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let store = root.path().join("store");
    let home = root.path().join("rustup");
    let tc = home.join("toolchains/1.95.0-x86_64-unknown-linux-gnu");
    let rustc_path = tc.join("bin/rustc");
    let std_path = tc.join("lib/libstd.rlib");
    write(&rustc_path, b"rustc-payload");
    write(&std_path, b"std-payload");

    let has_inode_identity = inode_key(&std::fs::metadata(&rustc_path).unwrap()).is_some();

    let mut hash_calls = 0u64;
    let first = link_rustup_home_with_hasher(&store, &home, |file, interrupted| {
        hash_calls += 1;
        hash_file(file, interrupted)
    });
    assert_eq!(first.files, 2);
    assert_eq!(first.new_objects, 2);
    assert_eq!(hash_calls, 2);

    // Re-running on an already-linked home must skip BLAKE3 hashing for
    // every file whose inode is already in the store.
    hash_calls = 0;
    let second = link_rustup_home_with_hasher(&store, &home, |file, interrupted| {
        hash_calls += 1;
        hash_file(file, interrupted)
    });
    assert_eq!(second.files, 2);
    assert_eq!(second.new_objects, 0);
    assert_eq!(second.deduplicated_files, 0);
    assert_eq!(second.skipped_files, 0);
    if has_inode_identity {
        assert_eq!(
            hash_calls, 0,
            "already-linked files must be skipped before BLAKE3 hashing"
        );
    }

    // Add one duplicate copy (unlinked) and one brand-new file; only the
    // two unlinked files should be hashed while the already-linked files
    // remain skipped.
    let tc2 = home.join("toolchains/nightly-2026-08-15");
    write(&tc2.join("bin/rustc"), b"rustc-payload");
    write(&tc2.join("lib/libcore.rlib"), b"core-payload");

    hash_calls = 0;
    let third = link_rustup_home_with_hasher(&store, &home, |file, interrupted| {
        hash_calls += 1;
        hash_file(file, interrupted)
    });
    assert_eq!(third.files, 4);
    assert_eq!(third.deduplicated_files, 1);
    assert_eq!(third.new_objects, 1);
    assert_eq!(third.skipped_files, 0);
    if has_inode_identity {
        assert_eq!(
            hash_calls, 2,
            "only the two newly added unlinked files should be hashed"
        );
    }

    // A fourth pass across both toolchains hashes nothing at all.
    hash_calls = 0;
    let fourth = link_rustup_home_with_hasher(&store, &home, |file, interrupted| {
        hash_calls += 1;
        hash_file(file, interrupted)
    });
    assert_eq!(fourth.files, 4);
    assert_eq!(fourth.deduplicated_files, 0);
    assert_eq!(fourth.new_objects, 0);
    if has_inode_identity {
        assert_eq!(hash_calls, 0);
    }
}

#[test]
fn executable_bit_keeps_objects_apart() {
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let store = root.path().join("store");
    let dir = root.path().join("toolchains/t");
    write(&dir.join("a"), b"same");
    write(&dir.join("b"), b"same");
    crate::platform::fs::permissions::make_executable(&dir.join("b")).unwrap();
    link_toolchain_dir(&store, &dir);
    if crate::platform::fs::permissions::mode(&dir.join("b")).is_some() {
        assert!(!same(&dir.join("a"), &dir.join("b")));
    }
}

#[test]
fn gc_drops_objects_no_toolchain_links() {
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let store = root.path().join("store");
    let home = root.path().join("home");
    write(&home.join("toolchains/old/bin/rustc"), b"old");
    write(&home.join("toolchains/new/bin/rustc"), b"new");
    link_rustup_home(&store, &home);
    assert_eq!(gc_unreferenced_objects(&store), (0, 0));

    std::fs::remove_dir_all(home.join("toolchains/old")).unwrap();
    assert_eq!(gc_unreferenced_objects(&store), (1, 3));
    assert_eq!(
        std::fs::read(home.join("toolchains/new/bin/rustc")).unwrap(),
        b"new"
    );
}

#[test]
fn use_stamps_share_bare_and_triple_names() {
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let store = root.path().join("store");
    let host = crate::platform::host::facts::triple();
    record_use(&store, "nightly-2026-08-15");
    let missing = root.path().join("missing");
    assert!(last_used(&store, &format!("nightly-2026-08-15-{host}"), &missing).is_some());
    assert!(last_used(&store, "1.95.0", &missing).is_none());
}

#[test]
fn unused_window() {
    let now = SystemTime::now();
    let day = Duration::from_secs(24 * 60 * 60);
    assert!(unused_for(Some(now - day * 31), 30, now));
    assert!(!unused_for(Some(now - day * 2), 30, now));
    assert!(unused_for(None, 30, now));
}

#[test]
fn store_root_reads_paths_toolchain_store() {
    let root = PathBuf::from("/tmp/soldr-test-store-root");
    let paths = SoldrPaths::with_root(root.clone());
    assert_eq!(store_root(&paths), root.join("toolchain-store"));
}

#[test]
fn link_toolchain_dir_skips_read_only_lower_stamped_dirs() {
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let store = root.path().join("store");
    let lower_tc = root.path().join("lower/toolchains/1.98.1");
    write(&lower_tc.join("bin/rustc"), b"lower-rustc");
    write(
        &lower_tc.join(crate::core::scope::LOWER_TOOLCHAIN_STAMP),
        b"ok\n",
    );

    let stats = link_toolchain_dir(&store, &lower_tc);
    assert_eq!(stats, LinkStats::default());
    assert!(!store.join("objects").exists());
}

#[test]
fn link_rustup_home_until_stops_immediately_when_cancelled() {
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let store = root.path().join("store");
    let home = root.path().join("rustup");
    write(&home.join("toolchains/1.98.1/bin/rustc"), b"rustc");
    write(&home.join("toolchains/1.98.1/bin/cargo"), b"cargo");

    let mut hashed = 0usize;
    let (stats, completed) = link_rustup_home_with_hasher_until(
        &store,
        &home,
        |file, interrupted| {
            hashed += 1;
            hash_file(file, interrupted)
        },
        &|| true,
    );
    assert!(!completed);
    assert_eq!(hashed, 0);
    assert_eq!(stats, LinkStats::default());
}

#[test]
fn link_toolchain_dir_aborts_remaining_files_on_cross_device_error() {
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let store = root.path().join("store");
    let tc = root.path().join("rustup/toolchains/1.98.1");
    for idx in 0..8 {
        write(&tc.join(format!("bin/tool-{idx}")), b"payload");
    }

    let mut hashed = 0usize;
    let mut known_inodes = HashSet::new();
    let mut failing_hasher =
        |_file: &Path, _interrupted: &dyn Fn() -> bool| -> io::Result<String> {
            hashed += 1;
            Err(io::Error::from(io::ErrorKind::CrossesDevices))
        };
    let (stats, completed) = link_toolchain_dir_with_inodes(
        &store,
        &tc,
        VolumeKind::Writable,
        &mut known_inodes,
        &mut failing_hasher,
        &|| false,
    );
    assert!(completed);
    assert_eq!(
        hashed, 1,
        "a cross-device error must abort the toolchain walk after the first file"
    );
    assert_eq!(stats.skipped_files, 1);
}

/// soldr#4839: while a rustup mutation holds a home's lock, linking touches
/// nothing in that home and reports the toolchain as busy.
#[test]
fn linking_skips_a_home_whose_lock_is_held_by_a_mutation() {
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let store = root.path().join("store");
    let home = root.path().join("rustup");
    let rustc = home.join("toolchains/1.98.1/bin/rustc");
    write(&rustc, b"rustc");

    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let holder_home = home.clone();
    let holder = std::thread::spawn(move || {
        crate::core::rustup_home_lock::with_rustup_home_lock(&holder_home, "install", |_guard| {
            locked_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            Ok::<(), crate::core::SoldrError>(())
        })
        .unwrap();
    });
    locked_rx.recv().unwrap();

    let (busy, completed) = link_rustup_home_until(&store, &home, &|| false);
    assert!(completed);
    assert_eq!(busy.busy_toolchains, 1);
    assert_eq!(busy.files, 0);
    assert!(!store.join("objects").exists() || collect_store_inodes(&store).is_empty());

    release_tx.send(()).unwrap();
    holder.join().unwrap();
    let linked = link_rustup_home(&store, &home);
    assert_eq!(linked.busy_toolchains, 0);
    assert_eq!(linked.new_objects, 1);
}

/// A build that needs the rustup home must not wait until every toolchain is
/// hashed: the walk stops inside the file it is reading, the build gets the
/// lock, and a later pass links the rest.
#[test]
fn linking_lets_a_waiting_mutation_in_before_the_file_is_hashed() {
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let store = root.path().join("store");
    let home = root.path().join("rustup");
    let toolchain = home.join("toolchains/1.98.1");
    let chunk = usize::try_from(HASH_CHUNK_BYTES).unwrap();
    for name in ["a", "b", "c"] {
        write(
            &toolchain.join("bin").join(name),
            &name.repeat(3 * chunk).into_bytes(),
        );
    }

    let mut waiter = None;
    let mut started = 0usize;
    let (stats, completed) = link_rustup_home_with_hasher_until(
        &store,
        &home,
        |file, interrupted| {
            started += 1;
            if waiter.is_none() {
                let home = home.clone();
                waiter = Some(std::thread::spawn(move || {
                    crate::core::rustup_home_lock::with_rustup_home_lock(
                        &home,
                        "prepare toolchain",
                        |_guard| Ok::<(), crate::core::SoldrError>(()),
                    )
                }));
                let probe = MutationWaitProbe::new(file.ancestors().nth(4).unwrap());
                let deadline = std::time::Instant::now() + Duration::from_secs(30);
                while !probe.is_waiting() {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "no mutation announced"
                    );
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            hash_file(file, interrupted)
        },
        &|| false,
    );
    waiter.unwrap().join().unwrap().unwrap();
    assert!(completed, "only a caller's stop ends the whole pass");
    assert_eq!(started, 1, "the walk went on while a mutation was waiting");
    assert_eq!(stats.new_objects, 0);
    assert_eq!(stats.busy_toolchains, 1);

    let later = link_rustup_home(&store, &home);
    assert_eq!(later.busy_toolchains, 0);
    assert_eq!(later.new_objects, 3);
}

/// soldr#4848: rustup rewrites its records under `lib/rustlib/` through the
/// existing inode. Two homes holding the same toolchain must not share them:
/// a `target add` in one would rewrite the other's component list.
#[test]
fn rustup_records_stay_private_to_each_home() {
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let store = root.path().join("store");
    let name = "toolchains/1.85.0-x86_64-unknown-linux-gnu";
    let homes = [root.path().join("home-a"), root.path().join("home-b")];
    for home in &homes {
        let dir = home.join(name);
        write(&dir.join("bin/rustc"), b"rustc-bytes");
        write(&dir.join("lib/rustlib/components"), b"rustc-x86_64\n");
        write(
            &dir.join("lib/rustlib/multirust-config.toml"),
            b"config_version = \"1\"\n",
        );
        write(&dir.join("lib/rustlib/x86_64/lib/libstd.rlib"), b"std");
    }
    for home in &homes {
        let stats = link_rustup_home(&store, home);
        assert_eq!(stats.files, 2, "records are not counted as store files");
        assert_eq!(stats.detached_records, 0);
    }
    let [a, b] = homes.map(|home| home.join(name));
    assert!(
        same(&a.join("bin/rustc"), &b.join("bin/rustc")),
        "payload is shared"
    );
    assert!(same(
        &a.join("lib/rustlib/x86_64/lib/libstd.rlib"),
        &b.join("lib/rustlib/x86_64/lib/libstd.rlib")
    ));

    // What `rustup target add` does in home A: write through the inode.
    let components = a.join("lib/rustlib/components");
    assert!(!same(&components, &b.join("lib/rustlib/components")));
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&components)
        .unwrap();
    std::io::Write::write_all(&mut file, b"rust-std-wasm32-unknown-unknown\n").unwrap();
    drop(file);
    assert_eq!(
        std::fs::read(b.join("lib/rustlib/components")).unwrap(),
        b"rustc-x86_64\n",
        "home B's component list must not change"
    );
}

/// soldr#4848: homes an earlier soldr already linked share their records.
/// The next pass gives each record its own inode again, content unchanged.
#[test]
fn records_an_earlier_pass_hardlinked_are_detached() {
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let store = root.path().join("store");
    let name = "toolchains/1.85.0-x86_64-unknown-linux-gnu";
    let a = root.path().join("home-a").join(name);
    let b = root.path().join("home-b").join(name);
    write(&a.join("lib/rustlib/components"), b"rustc-x86_64\n");
    std::fs::create_dir_all(b.join("lib/rustlib")).unwrap();
    std::fs::hard_link(
        a.join("lib/rustlib/components"),
        b.join("lib/rustlib/components"),
    )
    .unwrap();
    assert!(same(
        &a.join("lib/rustlib/components"),
        &b.join("lib/rustlib/components")
    ));

    let stats = link_rustup_home(&store, &root.path().join("home-a"));
    assert_eq!(stats.detached_records, 1);
    assert!(!same(
        &a.join("lib/rustlib/components"),
        &b.join("lib/rustlib/components")
    ));
    assert_eq!(
        std::fs::read(a.join("lib/rustlib/components")).unwrap(),
        b"rustc-x86_64\n"
    );
    // A second pass has nothing left to detach.
    assert_eq!(
        link_rustup_home(&store, &root.path().join("home-a")).detached_records,
        0
    );
}

/// soldr#4849: the stamp lives in the home, so a second root with its own
/// store still sees that the toolchain is in use.
#[test]
fn home_use_stamps_are_seen_by_every_root_sharing_the_home() {
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let home = root.path().join("home");
    let now = SystemTime::now();
    let week = Duration::from_secs(7 * 24 * 60 * 60);

    // No toolchains directory: not a rustup home, nothing is written.
    record_home_use(&home, "nightly-2026-08-15");
    assert!(!home.join(HOME_USE_DIR).exists());

    std::fs::create_dir_all(home.join("toolchains")).unwrap();
    assert!(!home_used_within(&home, "nightly-2026-08-15", week, now));
    record_home_use(&home, "nightly-2026-08-15");
    // Bare and host-qualified names share one stamp.
    let host = crate::platform::host::facts::triple();
    assert!(home_used_within(
        &home,
        &format!("nightly-2026-08-15-{host}"),
        week,
        now
    ));
    assert!(!home_used_within(&home, "1.85.0", week, now));
    // Idle past the threshold: no longer protected.
    assert!(!home_used_within(
        &home,
        "nightly-2026-08-15",
        week,
        now + week + week
    ));
}

/// soldr#5193: a toolchain on overlayfs (the runner-home base's read-only
/// lower) or a read-only volume is never hardlinked into the store, because
/// `link(2)` would copy every file up into the job's RAM upper.
#[test]
fn toolchains_on_overlay_or_read_only_volumes_are_never_hardlinked() {
    for kind in [VolumeKind::CopyOnWriteOverlay, VolumeKind::ReadOnly] {
        let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let store = root.path().join("store");
        let toolchain = root.path().join("home/.rustup/toolchains/stable");
        let rustc = toolchain.join("bin/rustc");
        write(&rustc, b"shared-lower-rustc");

        let stats = link_toolchain_dir_on(&store, &toolchain, kind);

        assert_eq!(stats.read_only_toolchains, 1, "{kind:?}");
        assert_eq!(stats.files, 0, "{kind:?}");
        assert_eq!(stats.new_objects, 0, "{kind:?}");
        assert_eq!(link_count(&rustc).unwrap(), 1, "{kind:?}");
        assert!(!store.join("objects").exists(), "{kind:?}");
    }
}

#[test]
fn rustup_home_on_overlay_links_nothing() {
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let store = root.path().join("store");
    let home = root.path().join("rustup");
    let rustc = home.join("toolchains/stable/bin/rustc");
    write(&rustc, b"shared-lower-rustc");

    TEST_VOLUME_KIND.with(|kind| kind.set(VolumeKind::CopyOnWriteOverlay));
    let stats = link_rustup_home(&store, &home);
    TEST_VOLUME_KIND.with(|kind| kind.set(VolumeKind::Writable));

    assert_eq!(stats.read_only_toolchains, 1);
    assert_eq!(link_count(&rustc).unwrap(), 1);
    assert!(!store.join("objects").exists());
}

#[test]
fn writable_toolchains_are_still_deduplicated() {
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let store = root.path().join("store");
    let toolchain = root.path().join("home/.rustup/toolchains/stable");
    let rustc = toolchain.join("bin/rustc");
    write(&rustc, b"writable-rustc");

    let stats = link_toolchain_dir_on(&store, &toolchain, VolumeKind::Writable);

    assert_eq!(stats.read_only_toolchains, 0);
    assert_eq!(stats.new_objects, 1);
    assert_eq!(link_count(&rustc).unwrap(), 2);
}

/// The soldr <-> host contract (`contracts/soldr-host-contract.v1.json`,
/// `rules.hardlink`) says which volume kinds a toolchain may be hardlinked
/// from. gh-runner's shared toolchain lower and runner-home overlay rely on
/// it: every kind outside `link_from` must link nothing.
#[test]
fn hardlinking_follows_the_host_contract_link_from_rule() {
    const CONTRACT: &str = include_str!("../../../contracts/soldr-host-contract.v1.json");
    let contract: serde_json::Value = serde_json::from_str(CONTRACT).expect("contract parses");
    let names = |key: &str| -> Vec<String> {
        contract["rules"]["hardlink"][key]
            .as_array()
            .expect("string list")
            .iter()
            .map(|v| v.as_str().expect("string").to_owned())
            .collect()
    };
    let link_from = names("link_from");
    let all = [
        VolumeKind::Writable,
        VolumeKind::CopyOnWriteOverlay,
        VolumeKind::ReadOnly,
    ];
    // Exhaustive: a new VolumeKind fails to compile here until the contract
    // (soldr-fetch host_contract::volume_kind_name) names it.
    let wire = |kind: VolumeKind| match kind {
        VolumeKind::Writable => "writable",
        VolumeKind::CopyOnWriteOverlay => "copy-on-write-overlay",
        VolumeKind::ReadOnly => "read-only",
    };
    assert_eq!(
        names("volume_kinds"),
        all.iter().map(|k| wire(*k).to_owned()).collect::<Vec<_>>()
    );
    for kind in all {
        let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let store = root.path().join("store");
        let toolchain = root.path().join("home/.rustup/toolchains/stable");
        let rustc = toolchain.join("bin/rustc");
        write(&rustc, b"contract-rustc");

        let stats = link_toolchain_dir_on(&store, &toolchain, kind);

        let allowed = link_from.iter().any(|name| name == wire(kind));
        assert_eq!(link_count(&rustc).unwrap() > 1, allowed, "{kind:?}");
        assert_eq!(stats.read_only_toolchains == 1, !allowed, "{kind:?}");
    }
}

/// soldr#5571: concurrent cold-store linking of identical files must recover
/// from `AlreadyExists` races by deduplicating instead of skipping files, and
/// sibling temp filenames must never collide across threads in one process.
#[test]
fn concurrent_cold_store_linking_deduplicates_without_skipping() {
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let store = root.path().join("store");
    let thread_count = 8usize;
    let file_count = 24usize;

    let mut homes = Vec::with_capacity(thread_count);
    for worker in 0..thread_count {
        let home = root.path().join(format!("home-{worker}"));
        let tc = home.join("toolchains/1.99.0");
        for idx in 0..file_count {
            write(
                &tc.join(format!("bin/tool-{idx}")),
                format!("shared-payload-{idx}").as_bytes(),
            );
        }
        homes.push(home);
    }

    let barrier = std::sync::Arc::new(std::sync::Barrier::new(thread_count));
    let mut handles = Vec::with_capacity(thread_count);
    for home in &homes {
        let store = store.clone();
        let home = home.clone();
        let barrier = std::sync::Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            link_rustup_home(&store, &home)
        }));
    }

    let mut total_new = 0u64;
    let mut total_dedup = 0u64;
    let mut total_skipped = 0u64;
    for handle in handles {
        let stats = handle.join().unwrap();
        total_new += stats.new_objects;
        total_dedup += stats.deduplicated_files;
        total_skipped += stats.skipped_files;
    }

    assert_eq!(
        total_skipped, 0,
        "AlreadyExists races must deduplicate instead of incrementing skipped_files"
    );
    assert_eq!(total_new, file_count as u64);
    assert_eq!(total_dedup, ((thread_count - 1) * file_count) as u64);
    for idx in 0..file_count {
        let baseline = homes[0].join(format!("toolchains/1.99.0/bin/tool-{idx}"));
        for home in &homes[1..] {
            let other = home.join(format!("toolchains/1.99.0/bin/tool-{idx}"));
            assert!(
                same(&baseline, &other),
                "worker file {other:?} must share inode with {baseline:?}"
            );
        }
    }
}

/// soldr#5571: `detach_shared_record` must return an error when link count
/// cannot be read, and `walk_toolchain_dir` must count detach failures in
/// `skipped_files` instead of silently swallowing them.
#[test]
fn detach_shared_record_surfaces_errors_instead_of_swallowing() {
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let missing = root.path().join("does-not-exist");
    let err = detach_shared_record(&missing)
        .expect_err("unreadable link_count must fail closed instead of returning Ok(false)");
    assert_eq!(err.kind(), io::ErrorKind::NotFound);

    let store = root.path().join("store");
    let name = "toolchains/1.85.0-x86_64-unknown-linux-gnu";
    let a = root.path().join("home-a").join(name);
    let b = root.path().join("home-b").join(name);
    let record_a = a.join("lib/rustlib/components");
    let record_b = b.join("lib/rustlib/components");
    write(&record_a, b"rustc-x86_64\n");
    std::fs::create_dir_all(b.join("lib/rustlib")).unwrap();
    std::fs::hard_link(&record_a, &record_b).unwrap();

    let rustlib_dir = a.join("lib/rustlib");
    crate::platform::fs::permissions::restore_mode(&rustlib_dir, Some(0o555)).unwrap();
    let read_only = std::fs::write(rustlib_dir.join("probe"), b"x").is_err();
    let stats = read_only.then(|| link_rustup_home(&store, &root.path().join("home-a")));
    crate::platform::fs::permissions::restore_mode(&rustlib_dir, Some(0o755)).unwrap();

    if let Some(stats) = stats {
        assert_eq!(stats.detached_records, 0);
        assert_eq!(
            stats.skipped_files, 1,
            "failed detach_shared_record must be counted in skipped_files"
        );
    }
}

/// soldr#5571: sibling temp filenames include a process-wide atomic sequence
/// counter alongside PID so same-process threads never collide on temp paths.
#[test]
fn sibling_temp_paths_are_unique_across_calls_in_same_process() {
    let target = Path::new("/tmp/toolchain/bin/rustc");
    let store_a = sibling_temp_path(target, "soldr-store");
    let store_b = sibling_temp_path(target, "soldr-store");
    let detach_a = sibling_temp_path(target, "soldr-detach");
    let detach_b = sibling_temp_path(target, "soldr-detach");

    assert_ne!(store_a, store_b);
    assert_ne!(detach_a, detach_b);
    assert_eq!(store_a.parent(), target.parent());
    assert_eq!(detach_a.parent(), target.parent());
}
