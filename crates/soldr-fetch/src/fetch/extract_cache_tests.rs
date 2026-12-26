use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

fn profile(options: &str) -> Profile {
    Profile {
        archive_sha256: sha256_of(b"test archive"),
        extractor: "fixture/1".into(),
        options: options.into(),
    }
}

async fn install(root: Option<&Path>, dest: &Path, count: &AtomicUsize) {
    materialize(root, profile(""), dest, async |dir| {
        count.fetch_add(1, Ordering::Relaxed);
        fs::write(dir.join("payload"), b"content")?;
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(fs::read(dest.join("payload")).unwrap(), b"content");
}

#[test]
fn proxy_tree_quota_is_independent_and_skips_live_entries() {
    use crate::fetch::proxy::{quota, routes::Routes, store};

    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root = dir.path().join("trees");
    let add_tree = |name: &str, used| {
        let profile = profile(name);
        let key = profile.key();
        populate(&root, profile, |tree| {
            fs::write(tree.join("payload"), name)?;
            Ok(())
        })
        .unwrap();
        let path = root.join("v1").join(&key);
        let mut stamp = read_valid_stamp(&path, &key, None, false).unwrap();
        stamp.last_access = used;
        write_json(&path.join("stamp.json"), &stamp).unwrap();
        (key, path)
    };
    let (_, old) = add_tree("old", 1);
    let (_, new) = add_tree("new", 2);
    let (key, live) = add_tree("pin", 0);
    let live_lease = lease_tree(&root, &key).unwrap();
    assert_eq!(live_lease.path(), live.join("tree"));
    let publishing_key = "b".repeat(64);
    let publishing = root.join("v1").join(&publishing_key);
    fs::create_dir_all(&publishing).unwrap();
    let publisher = acquire(&lock_path(&root, &publishing_key)).unwrap();
    let abandoned = root.join("tmp/tree-abandoned");
    File::create(&abandoned)
        .unwrap()
        .set_modified(UNIX_EPOCH)
        .unwrap();
    let staging_lease = crate::fetch::proxy::quota::lease_blocking(&root).unwrap();
    let incomplete = root.join("v1").join("a".repeat(64));
    fs::create_dir_all(&incomplete).unwrap();
    let add_blob = |contents: &[u8], used| {
        let path = store::blob_path(dir.path(), &sha256_of(contents));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, contents).unwrap();
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(used)
            .unwrap();
        path
    };
    let old_blob = add_blob(b"old", UNIX_EPOCH);
    let new_blob = add_blob(b"new", SystemTime::now());
    let policy = dir.path().join("policy.yml");
    fs::write(
        &policy,
        "url_cache:\n  version: 1\n  tree_max_bytes: 6\n  tiers:\n    default: {max_bytes: 3}\n  routes:\n    example: {prefix: example.org/, mode: immutable}\n",
    )
    .unwrap();
    let routes = Routes::load(Some(&policy), dir.path()).unwrap();
    quota::gc(dir.path(), &routes.quotas).unwrap();
    assert!(!old_blob.exists());
    assert!(new_blob.exists());
    assert!(!old.exists());
    assert!(new.exists());
    assert!(live.exists());
    assert!(!incomplete.exists());
    assert!(publishing.exists());
    assert!(abandoned.exists());
    assert_eq!(stats(&root), (2, 6));
    let counters: Stats =
        serde_json::from_reader(File::open(root.join("stats.json")).unwrap()).unwrap();
    assert_eq!(counters.extract_misses, 3);

    drop(publisher);
    drop(staging_lease);
    let report = gc(&root, 0).unwrap();
    assert!(report.busy);
    assert_eq!(report.kept_bytes, 3);
    assert!(live.exists());
    assert!(!new.exists());
    assert!(!publishing.exists());
    assert!(!abandoned.exists());
    drop(live_lease);
    assert!(!gc(&root, 0).unwrap().busy);
    assert!(!live.exists());
}

async fn coexist(root: &Path, count: &AtomicUsize) {
    let first = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let second = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let third = kernal_api::fs::TemporaryDirectory::new().unwrap();
    kernal_api::rt::tokio::join!(
        install(Some(root), first.path(), count),
        install(Some(root), second.path(), count),
        install(Some(root), third.path(), count),
    );
    assert_eq!(fs::read_dir(root.join("v1")).unwrap().count(), 1);
}

#[test]
fn concurrent_publishers_extract_once_and_corrupt_tree_is_recovered() {
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let count = AtomicUsize::new(0);
    let runtime = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    runtime.block_on(coexist(root.path(), &count));
    assert_eq!(count.load(Ordering::Relaxed), 1);

    let entry = root.path().join("v1").join(profile("").key());
    fs::remove_file(entry.join("stamp.json")).unwrap();
    runtime.block_on(coexist(root.path(), &count));
    assert_eq!(count.load(Ordering::Relaxed), 2);

    let payload = entry.join("tree/payload");
    let file = File::open(&payload).unwrap();
    permissions::make_writable_like(&file, &file.metadata().unwrap().permissions()).unwrap();
    fs::write(&payload, b"short").unwrap();
    runtime.block_on(coexist(root.path(), &count));
    assert_eq!(count.load(Ordering::Relaxed), 3);

    let file = File::open(&payload).unwrap();
    let mode = file.metadata().unwrap().permissions();
    permissions::make_writable_like(&file, &mode).unwrap();
    fs::write(&payload, b"altered").unwrap();
    fs::set_permissions(&payload, mode).unwrap();
    assert_eq!(verify(root.path()).unwrap(), [profile("").key()]);
    runtime.block_on(coexist(root.path(), &count));
    assert_eq!(count.load(Ordering::Relaxed), 4);

    let key = profile("").key();
    let mut stamp = read_valid_stamp(&entry, &key, None, false).unwrap();
    stamp.profile.extractor = "fixture/0".into();
    write_json(&entry.join("stamp.json"), &stamp).unwrap();
    runtime.block_on(coexist(root.path(), &count));
    assert_eq!(count.load(Ordering::Relaxed), 5);

    let stats: Stats =
        serde_json::from_reader(File::open(root.path().join("stats.json")).unwrap()).unwrap();
    assert_eq!(
        (stats.extract_misses, stats.extract_hits, stats.quarantined),
        (5, 10, 4)
    );
}

#[test]
fn failed_extraction_is_retryable_and_disabled_cache_extracts_directly() {
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let dest = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let runtime = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let count = AtomicUsize::new(0);
    let result = runtime.block_on(materialize(
        Some(root.path()),
        profile(""),
        dest.path(),
        async |dir| {
            fs::write(dir.join("partial"), b"incomplete")?;
            Err(invalid("interrupted extraction").into())
        },
    ));
    assert!(result.is_err());
    assert_eq!(fs::read_dir(root.path().join("v1")).unwrap().count(), 0);
    runtime.block_on(install(None, dest.path(), &count));
    assert_eq!(count.load(Ordering::Relaxed), 1);
    assert_eq!(fs::read_dir(root.path().join("v1")).unwrap().count(), 0);
    let fresh = kernal_api::fs::TemporaryDirectory::new().unwrap();
    runtime.block_on(install(Some(root.path()), fresh.path(), &count));
    assert_eq!(count.load(Ordering::Relaxed), 2);
}

#[test]
fn extract_options_and_version_publish_distinct_trees() {
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let mut updated = profile("");
    updated.extractor = "fixture/2".into();
    for recipe in [profile(""), profile("filtered"), updated] {
        let key = recipe.key();
        assert!(populate(root.path(), recipe, |tree| {
            fs::write(tree.join("payload"), &key)?;
            Ok(())
        })
        .unwrap());
        let payload = root.path().join("v1").join(&key).join("tree/payload");
        assert_eq!(fs::read_to_string(payload).unwrap(), key);
    }
}

#[test]
fn format_windows_extended_path_handles_drive_unc_relative_and_idempotency() {
    assert_eq!(
        format_windows_extended_path(r"C:\Users\runner\.soldr\bin\syslib\mingw-w64-gcc"),
        r"\\?\C:\Users\runner\.soldr\bin\syslib\mingw-w64-gcc"
    );
    assert_eq!(
        format_windows_extended_path("C:/Users/runner/a/./b/../c/header.h"),
        r"\\?\C:\Users\runner\a\c\header.h"
    );
    assert_eq!(format_windows_extended_path(r"C:\"), r"\\?\C:\");
    assert_eq!(
        format_windows_extended_path(r"\\server\share\dir\sub\file.txt"),
        r"\\?\UNC\server\share\dir\sub\file.txt"
    );
    assert_eq!(
        format_windows_extended_path("//server/share/a/./b/../file.txt"),
        r"\\?\UNC\server\share\a\file.txt"
    );
    // Already-prefixed extended and device paths are idempotent.
    assert_eq!(
        format_windows_extended_path(r"\\?\C:\already\extended\path"),
        r"\\?\C:\already\extended\path"
    );
    assert_eq!(
        format_windows_extended_path(r"\\?\UNC\server\share\already"),
        r"\\?\UNC\server\share\already"
    );
    assert_eq!(
        format_windows_extended_path(r"\\.\pipe\soldr-daemon"),
        r"\\.\pipe\soldr-daemon"
    );
    // Relative and POSIX paths are left untouched.
    assert_eq!(
        format_windows_extended_path("relative/path/file.h"),
        "relative/path/file.h"
    );
    assert_eq!(
        format_windows_extended_path("/home/runner/.soldr/bin/syslib"),
        "/home/runner/.soldr/bin/syslib"
    );
}

#[test]
fn copy_tree_handles_deeply_nested_paths_exceeding_max_path() {
    let src = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let dst_linked = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let dst_independent = kernal_api::fs::TemporaryDirectory::new().unwrap();

    // Construct a deeply nested tree mirroring MinGW's C++ stdlib headers
    // whose full path exceeds Windows' legacy 260-character MAX_PATH limit.
    let mut rel = PathBuf::from("package/x86_64-w64-mingw32/include/c++/15.3.0");
    for segment in [
        "experimental_long_subdir_segment_alpha_0001",
        "experimental_long_subdir_segment_beta_0002",
        "experimental_long_subdir_segment_gamma_0003",
        "experimental_long_subdir_segment_delta_0004",
        "experimental_long_subdir_segment_epsilon_0005",
    ] {
        rel.push(segment);
    }
    let rel_file = rel.join("very_long_standard_library_header_name.hpp");
    let src_file = src.path().join(&rel_file);
    assert!(
        src_file.as_os_str().len() > 260,
        "test fixture path must exceed 260 chars (got {})",
        src_file.as_os_str().len()
    );
    fs::create_dir_all(to_windows_long_path(src_file.parent().unwrap())).unwrap();
    fs::write(to_windows_long_path(&src_file), b"// mingw deep header\n").unwrap();

    copy_tree(src.path(), dst_linked.path(), false).unwrap();
    let copied_linked = to_windows_long_path(&dst_linked.path().join(&rel_file));
    assert_eq!(fs::read(&copied_linked).unwrap(), b"// mingw deep header\n");

    copy_tree(src.path(), dst_independent.path(), true).unwrap();
    let copied_independent = to_windows_long_path(&dst_independent.path().join(&rel_file));
    assert_eq!(
        fs::read(&copied_independent).unwrap(),
        b"// mingw deep header\n"
    );
}

#[test]
fn try_publish_is_idempotent_when_entry_already_published() {
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    prepare(root.path()).unwrap();
    let profile_a = Profile::new(&"b".repeat(64), "syslib-tar-zst/1", "");
    let profile_b = Profile::new(&"b".repeat(64), "syslib-tar-zst/1", "");
    let key = profile_a.key();
    let entry = root.path().join("v1").join(&key);

    // First publisher populates `entry`.
    let staging_a = stage(root.path()).unwrap();
    fs::write(staging_a.path().join("tree/libbz2.a"), b"bz2").unwrap();
    seal_tree(staging_a.path(), profile_a).unwrap();
    assert!(try_publish(staging_a.path(), &entry).unwrap());

    // Second publisher stages the same content-addressed key and races
    // `try_publish` against the already-present entry: must NOT fail with EEXIST.
    let staging_b = stage(root.path()).unwrap();
    fs::write(staging_b.path().join("tree/libbz2.a"), b"bz2").unwrap();
    seal_tree(staging_b.path(), profile_b).unwrap();
    assert!(try_publish(staging_b.path(), &entry)
        .expect("already-published entry must be idempotent, not EEXIST"));
    assert_eq!(fs::read(entry.join("tree/libbz2.a")).unwrap(), b"bz2");
}
