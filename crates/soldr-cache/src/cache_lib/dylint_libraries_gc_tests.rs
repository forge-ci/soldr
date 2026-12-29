use super::*;
use kernal_api::fs::{set_file_mtime, FileTime};

const DAY: Duration = Duration::from_secs(24 * 60 * 60);
const HOUR: Duration = Duration::from_secs(60 * 60);

fn age_tree(path: &Path, when: SystemTime) {
    let mut stack = vec![path.to_path_buf()];
    let mut all = Vec::new();
    while let Some(current) = stack.pop() {
        all.push(current.clone());
        if fs::symlink_metadata(&current).is_ok_and(|m| m.is_dir() && !is_link_or_reparse(&m)) {
            for entry in fs::read_dir(&current).unwrap() {
                stack.push(entry.unwrap().path());
            }
        }
    }
    let stamp = FileTime::from_system_time(when);
    for item in all.iter().rev() {
        set_file_mtime(item, stamp).unwrap();
    }
}

fn make_lib(root: &Path, name: &str, payload: &[u8], when: SystemTime) -> PathBuf {
    let dir = root.join("dylint").join("libraries").join(name);
    fs::create_dir_all(dir.join("release")).unwrap();
    fs::write(dir.join("release").join("liblint.so"), payload).unwrap();
    fs::write(dir.join(".last-used"), b"").unwrap();
    age_tree(&dir, when);
    dir
}

fn make_closure(root: &Path, name: &str, when: SystemTime) -> PathBuf {
    let dir = root.join("dylint").join("libraries").join(name);
    fs::create_dir_all(dir.join(".soldr-links")).unwrap();
    fs::create_dir_all(dir.join(".soldr-libraries")).unwrap();
    fs::write(dir.join(".last-used"), b"").unwrap();
    age_tree(&dir, when);
    dir
}

fn make_inner_variant(
    closure: &Path,
    variant_name: &str,
    payload: &[u8],
    when: SystemTime,
) -> PathBuf {
    let dir = closure.join(variant_name);
    fs::create_dir_all(dir.join("release")).unwrap();
    fs::write(dir.join("release").join("liblint.so"), payload).unwrap();
    age_tree(&dir, when);
    dir
}

fn make_lock(root: &Path, name: &str, when: SystemTime) -> PathBuf {
    let locks = root.join("dylint").join("libraries").join(LOCKS_DIR);
    fs::create_dir_all(&locks).unwrap();
    let lock = locks.join(format!("{name}.lock"));
    fs::write(&lock, b"").unwrap();
    set_file_mtime(&lock, FileTime::from_system_time(when)).unwrap();
    lock
}

#[test]
fn prefix_extraction_groups_by_toolchain_and_triple() {
    assert_eq!(
        toolchain_triple_prefix("nightly-2025-09-18-x86_64-unknown-linux-gnu-0123456789abcdef"),
        "nightly-2025-09-18-x86_64-unknown-linux-gnu"
    );
    assert_eq!(
        toolchain_triple_prefix("nightly-2025-09-18-aarch64-apple-darwin-deadbeef"),
        "nightly-2025-09-18-aarch64-apple-darwin"
    );
    assert_eq!(toolchain_triple_prefix("legacy-no-hash"), "");
}

#[test]
fn stale_evicted_recent_kept_and_hidden_metadata_preserved() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(tmp.path().join("owned"));
    let sibling = SoldrPaths::with_root(tmp.path().join("sibling"));
    let now = SystemTime::UNIX_EPOCH + 100 * DAY;

    let stale_name = "nightly-x86_64-unknown-linux-gnu-1111111111111111";
    let fresh_name = "nightly-x86_64-unknown-linux-gnu-2222222222222222";
    let stale_dir = make_lib(&paths.root, stale_name, &[b'a'; 1024], now - 8 * DAY);
    let stale_lock = make_lock(&paths.root, stale_name, now - 8 * DAY);
    let fresh_dir = make_lib(&paths.root, fresh_name, &[b'b'; 512], now - 2 * DAY);
    let sibling_dir = make_lib(&sibling.root, stale_name, &[b's'; 256], now - 30 * DAY);

    // Hidden metadata entries must never be removed.
    let closures = store_root(&paths).join(".closures-v2");
    fs::create_dir_all(&closures).unwrap();
    fs::write(closures.join("abc.json"), b"{}").unwrap();
    age_tree(&closures, now - 30 * DAY);

    // Recent lockfile mtime keeps an otherwise old directory alive.
    let lock_fresh_name = "nightly-x86_64-unknown-linux-gnu-3333333333333333";
    let lock_fresh_dir = make_lib(&paths.root, lock_fresh_name, &[b'c'; 256], now - 10 * DAY);
    let _lock_fresh = make_lock(&paths.root, lock_fresh_name, now - 1 * DAY);

    let report = sweep_default(&paths, now);
    assert_eq!(report.removed, 1, "{report:?}");
    assert_eq!(report.failed, 0, "{report:?}");
    assert!(report.bytes_reclaimed >= 1024, "{report:?}");
    assert!(!stale_dir.exists(), "stale >7d dir should be evicted");
    assert!(!stale_lock.exists(), "evicted dir's lock should be cleaned");
    assert!(fresh_dir.is_dir(), "fresh <7d dir must be kept");
    assert!(
        lock_fresh_dir.is_dir(),
        "recent lockfile mtime must protect active library"
    );
    assert!(
        closures.join("abc.json").is_file(),
        ".closures-v2 must stay"
    );
    assert!(
        store_root(&paths).join(LOCKS_DIR).is_dir(),
        ".locks must stay"
    );
    assert!(sibling_dir.is_dir(), "sibling root must be untouched");
}

#[test]
fn locked_library_is_skipped_by_key_lock_and_cargo_lock() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(tmp.path().join("owned"));
    let now = SystemTime::UNIX_EPOCH + 100 * DAY;

    let key_locked_name = "nightly-x86_64-unknown-linux-gnu-aaaaaaaaaaaaaaaa";
    let shared_locked_name = "nightly-x86_64-unknown-linux-gnu-bbbbbbbbbbbbbbbb";
    let cargo_locked_name = "nightly-x86_64-unknown-linux-gnu-cccccccccccccccc";
    let unlocked_name = "nightly-x86_64-unknown-linux-gnu-dddddddddddddddd";

    let key_locked_dir = make_lib(&paths.root, key_locked_name, b"key", now - 20 * DAY);
    let key_lock_path = make_lock(&paths.root, key_locked_name, now - 20 * DAY);
    let key_file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&key_lock_path)
        .unwrap();
    let _key_guard = try_lock_exclusive_owned(key_file).unwrap();

    let shared_locked_dir = make_lib(&paths.root, shared_locked_name, b"shared", now - 20 * DAY);
    let shared_lock_path = make_lock(&paths.root, shared_locked_name, now - 20 * DAY);
    let shared_file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&shared_lock_path)
        .unwrap();
    let _shared_guard = kernal_api::platform::fs::try_lock_shared_owned(shared_file).unwrap();

    let cargo_locked_dir = make_lib(&paths.root, cargo_locked_name, b"cargo", now - 20 * DAY);
    let cargo_lock_file_path = cargo_locked_dir.join(".cargo-lock");
    fs::write(&cargo_lock_file_path, b"").unwrap();
    age_tree(&cargo_locked_dir, now - 20 * DAY);
    let cargo_file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&cargo_lock_file_path)
        .unwrap();
    let _cargo_guard = try_lock_exclusive_owned(cargo_file).unwrap();

    let unlocked_dir = make_lib(&paths.root, unlocked_name, b"evict", now - 20 * DAY);

    let report = sweep_default(&paths, now);
    assert_eq!(report.removed, 1, "{report:?}");
    assert_eq!(report.retained, 3, "{report:?}");
    assert_eq!(report.failed, 0, "{report:?}");
    assert!(
        key_locked_dir.is_dir(),
        "exclusive key-locked dir must stay"
    );
    assert!(
        shared_locked_dir.is_dir(),
        "shared (--no-build) key-locked dir must stay"
    );
    assert!(cargo_locked_dir.is_dir(), "cargo-locked dir must stay");
    assert!(!unlocked_dir.exists(), "unlocked stale dir must be evicted");
}

#[test]
fn count_cap_keeps_newest_n_unlocked_per_prefix_plus_locked() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(tmp.path().join("owned"));
    let now = SystemTime::UNIX_EPOCH + 100 * DAY;

    // 7 fresh entries for prefix A: #1 is locked, #0,#2,#3,#4 should stay (4 unlocked),
    // #5 and #6 should be evicted.
    let mut prefix_a = Vec::new();
    for i in 0..7u32 {
        let name = format!("nightly-x86_64-unknown-linux-gnu-{i:016x}");
        let dir = make_lib(&paths.root, &name, &[b'x'; 128], now - (i + 1) * HOUR);
        prefix_a.push((name, dir));
    }
    let locked_lock = make_lock(&paths.root, &prefix_a[1].0, now - 2 * HOUR);
    let lock_file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&locked_lock)
        .unwrap();
    let _guard = try_lock_exclusive_owned(lock_file).unwrap();

    // 2 fresh entries for prefix B: well under cap of 4, both must stay.
    let b0 = make_lib(
        &paths.root,
        "nightly-aarch64-apple-darwin-0000000000000001",
        b"b0",
        now - 10 * HOUR,
    );
    let b1 = make_lib(
        &paths.root,
        "nightly-aarch64-apple-darwin-0000000000000002",
        b"b1",
        now - 11 * HOUR,
    );

    let report = sweep(&paths, now, DEFAULT_MAX_AGE, DEFAULT_KEEP_PER_PREFIX);
    assert_eq!(report.removed, 2, "{report:?}");
    assert_eq!(report.failed, 0, "{report:?}");
    for idx in [0, 1, 2, 3, 4] {
        assert!(
            prefix_a[idx].1.is_dir(),
            "prefix A entry {idx} should survive"
        );
    }
    assert!(
        !prefix_a[5].1.exists(),
        "prefix A entry 5 should be evicted"
    );
    assert!(
        !prefix_a[6].1.exists(),
        "prefix A entry 6 should be evicted"
    );
    assert!(b0.is_dir() && b1.is_dir(), "prefix B entries must survive");
}

#[test]
fn orphan_lock_files_are_cleaned_only_when_unlocked() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(tmp.path().join("owned"));
    let now = SystemTime::UNIX_EPOCH + 100 * DAY;

    let orphan_unlocked = make_lock(&paths.root, "nightly-x86_64-deadbeef00000001", now);
    let orphan_locked = make_lock(&paths.root, "nightly-x86_64-deadbeef00000002", now);
    let active_name = "nightly-x86_64-deadbeef00000003";
    let _active_dir = make_lib(&paths.root, active_name, b"keep", now - HOUR);
    let active_lock = make_lock(&paths.root, active_name, now - HOUR);

    let locked_file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&orphan_locked)
        .unwrap();
    let _guard = try_lock_exclusive_owned(locked_file).unwrap();

    let report = sweep_default(&paths, now);
    assert_eq!(report.orphan_locks_removed, 1, "{report:?}");
    assert!(!orphan_unlocked.exists(), "unlocked orphan lock removed");
    assert!(orphan_locked.exists(), "locked orphan lock preserved");
    assert!(active_lock.exists(), "live library lock preserved");
}

/// soldr#5243: a hot closure accumulating `<lint-crate>-<16-hex>` variants
/// across worktrees must retain only the newest unlocked variants per crate
/// while preserving canonical `<lint-crate>/` directories and metadata.
#[test]
fn inner_variants_beyond_keep_cap_are_evicted_inside_hot_closure() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(tmp.path().join("owned"));
    let now = SystemTime::UNIX_EPOCH + 100 * DAY;

    let closure_name = "nightly-2026-11-13-x86_64-unknown-linux-gnu-909fca1f8b245539";
    let closure = make_closure(&paths.root, closure_name, now - HOUR);
    let closure_lock = make_lock(&paths.root, closure_name, now - HOUR);

    // Canonical shared dir (no 16-hex suffix) must never be treated as a variant.
    let canonical = make_inner_variant(&closure, "ban_dirs_home_dir", &[b'c'; 512], now - HOUR);

    let mut crate_a = Vec::new();
    for i in 0..6u32 {
        let name = format!("ban_dirs_home_dir-{i:016x}");
        crate_a.push(make_inner_variant(
            &closure,
            &name,
            &[b'a'; 1024],
            now - (i + 1) * HOUR,
        ));
    }
    let mut crate_b = Vec::new();
    for i in 0..4u32 {
        let name = format!("enforce_lokr_boundary-{i:016x}");
        crate_b.push(make_inner_variant(
            &closure,
            &name,
            &[b'b'; 1024],
            now - (i + 1) * HOUR,
        ));
    }

    let report = sweep_default(&paths, now);
    assert_eq!(report.removed, 6, "{report:?}");
    assert_eq!(report.failed, 0, "{report:?}");
    assert!(report.bytes_reclaimed >= 6 * 1024, "{report:?}");
    assert!(closure.is_dir(), "hot parent closure must survive");
    assert!(
        closure_lock.is_file(),
        "parent closure lockfile must survive inner variant eviction"
    );
    assert!(canonical.is_dir(), "canonical crate dir must survive");
    assert!(closure.join(".soldr-links").is_dir());
    assert!(closure.join(".soldr-libraries").is_dir());

    for (idx, path) in crate_a.iter().enumerate().take(2) {
        assert!(path.is_dir(), "newest crate A variant {idx} kept");
    }
    for (idx, path) in crate_b.iter().enumerate().take(2) {
        assert!(path.is_dir(), "newest crate B variant {idx} kept");
    }
    for (idx, path) in crate_a.iter().enumerate().skip(2) {
        assert!(!path.exists(), "excess crate A variant {idx} evicted");
    }
    for (idx, path) in crate_b.iter().enumerate().skip(2) {
        assert!(!path.exists(), "excess crate B variant {idx} evicted");
    }
}

/// soldr#5243: stale inner variants (>7d) inside an otherwise hot parent
/// closure must be evicted even when under the per-crate count cap.
#[test]
fn stale_inner_variants_evicted_even_within_keep_cap_inside_hot_closure() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(tmp.path().join("owned"));
    let now = SystemTime::UNIX_EPOCH + 100 * DAY;

    let closure_name = "nightly-2026-11-13-x86_64-unknown-linux-gnu-aaaaaaaaaaaaaaaa";
    let closure = make_closure(&paths.root, closure_name, now - HOUR);
    let canonical = make_inner_variant(&closure, "ban_dirs_home_dir", &[b'c'; 256], now - HOUR);
    let stale_variant = make_inner_variant(
        &closure,
        "ban_dirs_home_dir-1111111111111111",
        &[b's'; 2048],
        now - 10 * DAY,
    );
    // Keep parent closure hot via .last-used.
    set_file_mtime(
        &closure.join(".last-used"),
        FileTime::from_system_time(now - HOUR),
    )
    .unwrap();

    let report = sweep_default(&paths, now);
    assert_eq!(report.removed, 1, "{report:?}");
    assert_eq!(report.failed, 0, "{report:?}");
    assert!(report.bytes_reclaimed >= 2048, "{report:?}");
    assert!(closure.is_dir(), "hot parent closure must survive");
    assert!(canonical.is_dir(), "canonical dir must survive");
    assert!(
        !stale_variant.exists(),
        "stale inner variant must be evicted"
    );
}

/// soldr#5243: inner variant eviction must skip a closure locked exclusively
/// or shared (`--no-build`), and skip an individual variant whose `.cargo-lock`
/// is held while still evicting unlocked sibling variants.
#[test]
fn inner_variants_respect_parent_locks_and_variant_cargo_lock() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(tmp.path().join("owned"));
    let now = SystemTime::UNIX_EPOCH + 100 * DAY;

    // Closure A: exclusive parent lock held -> all 4 variants retained.
    let name_a = "nightly-2026-11-13-x86_64-unknown-linux-gnu-aaaaaaaaaaaaaaaa";
    let closure_a = make_closure(&paths.root, name_a, now - HOUR);
    let lock_a_path = make_lock(&paths.root, name_a, now - HOUR);
    let a_variants: Vec<_> = (0..4u32)
        .map(|i| {
            make_inner_variant(
                &closure_a,
                &format!("lint_a-{i:016x}"),
                b"aaaa",
                now - (i + 1) * HOUR,
            )
        })
        .collect();
    let _guard_a = try_lock_exclusive_owned(
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_a_path)
            .unwrap(),
    )
    .unwrap();

    // Closure B: shared (`--no-build`) parent lock held -> all 4 variants retained.
    let name_b = "nightly-2026-11-13-x86_64-unknown-linux-gnu-bbbbbbbbbbbbbbbb";
    let closure_b = make_closure(&paths.root, name_b, now - HOUR);
    let lock_b_path = make_lock(&paths.root, name_b, now - HOUR);
    let b_variants: Vec<_> = (0..4u32)
        .map(|i| {
            make_inner_variant(
                &closure_b,
                &format!("lint_b-{i:016x}"),
                b"bbbb",
                now - (i + 1) * HOUR,
            )
        })
        .collect();
    let _guard_b = kernal_api::platform::fs::try_lock_shared_owned(
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_b_path)
            .unwrap(),
    )
    .unwrap();

    // Closure C: unlocked parent, 4 variants; #2 holds release/.cargo-lock, #3 is idle.
    let name_c = "nightly-2026-11-13-x86_64-unknown-linux-gnu-cccccccccccccccc";
    let closure_c = make_closure(&paths.root, name_c, now - HOUR);
    let lock_c_path = make_lock(&paths.root, name_c, now - HOUR);
    let c_variants: Vec<_> = (0..4u32)
        .map(|i| {
            make_inner_variant(
                &closure_c,
                &format!("lint_c-{i:016x}"),
                b"cccc",
                now - (i + 1) * HOUR,
            )
        })
        .collect();
    let c_cargo_lock_path = c_variants[2].join("release").join(".cargo-lock");
    fs::write(&c_cargo_lock_path, b"").unwrap();
    age_tree(&c_variants[2], now - 3 * HOUR);
    let _guard_c_cargo = try_lock_exclusive_owned(
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(&c_cargo_lock_path)
            .unwrap(),
    )
    .unwrap();

    let report = sweep_default(&paths, now);
    assert_eq!(report.removed, 1, "{report:?}");
    assert_eq!(report.failed, 0, "{report:?}");
    assert!(a_variants.iter().all(|p| p.is_dir()), "closure A protected");
    assert!(b_variants.iter().all(|p| p.is_dir()), "closure B protected");
    assert!(c_variants[0].is_dir() && c_variants[1].is_dir());
    assert!(
        c_variants[2].is_dir(),
        "cargo-locked inner variant must survive"
    );
    assert!(
        !c_variants[3].exists(),
        "unlocked excess inner variant must be evicted"
    );
    assert!(lock_c_path.is_file(), "parent closure lockfile preserved");
}

/// soldr#5243: broken variant symlinks are unlinked without touching or
/// deleting canonical `<crate>/` directories.
#[test]
fn broken_variant_symlinks_are_pruned_without_touching_canonical_dir() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(tmp.path().join("owned"));
    let now = SystemTime::UNIX_EPOCH + 100 * DAY;

    let closure_name = "nightly-2026-11-13-x86_64-unknown-linux-gnu-dddddddddddddddd";
    let closure = make_closure(&paths.root, closure_name, now - HOUR);
    let canonical = make_inner_variant(&closure, "ban_dirs_home_dir", &[b'k'; 512], now - HOUR);

    let live_link = closure.join("ban_dirs_home_dir-0000000000000001");
    let broken_link = closure.join("ban_dirs_home_dir-0000000000000002");
    if crate::platform::fs::links::create("ban_dirs_home_dir", &live_link, true).is_err() {
        return; // host cannot create directory symlinks (unprivileged Windows)
    }
    crate::platform::fs::links::create("missing_target", &broken_link, true).unwrap();

    let report = sweep_default(&paths, now);
    assert_eq!(report.removed, 1, "{report:?}");
    assert_eq!(report.failed, 0, "{report:?}");
    assert_eq!(report.bytes_reclaimed, 0, "unlinking symlink frees 0 bytes");
    assert!(
        fs::symlink_metadata(&broken_link).is_err(),
        "broken symlink must be pruned"
    );
    assert!(
        fs::symlink_metadata(&live_link).is_ok(),
        "live symlink must survive"
    );
    assert!(
        canonical.join("release").join("liblint.so").is_file(),
        "canonical dir contents must be untouched"
    );
}

#[test]
fn variant_crate_name_parses_only_crate_plus_16_hex() {
    assert_eq!(
        variant_crate_name("ban_dirs_home_dir-4fe92a2a2dca99d8"),
        Some("ban_dirs_home_dir")
    );
    assert_eq!(
        variant_crate_name("my-hyphenated-lint-0123456789abcdef"),
        Some("my-hyphenated-lint")
    );
    assert_eq!(variant_crate_name("ban_dirs_home_dir"), None);
    assert_eq!(
        variant_crate_name("nightly-2026-11-13-x86_64-unknown-linux-gnu"),
        None
    );
    assert_eq!(variant_crate_name(".hidden-0123456789abcdef"), None);
    assert_eq!(variant_crate_name("-0123456789abcdef"), None);
    assert_eq!(variant_crate_name("short-01234567"), None);
    assert_eq!(variant_crate_name("badhex-0123456789abcdeg"), None);
}

#[test]
fn excess_live_variant_symlinks_above_cap_are_pruned_without_deleting_canonical() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(tmp.path().join("owned"));
    let now = SystemTime::UNIX_EPOCH + 100 * DAY;

    let closure_name = "nightly-2026-11-13-x86_64-unknown-linux-gnu-eeeeeeeeeeeeeeee";
    let closure = make_closure(&paths.root, closure_name, now - HOUR);
    let canonical = make_inner_variant(&closure, "ban_dirs_home_dir", &[b'k'; 256], now - HOUR);

    let total = DEFAULT_KEEP_SYMLINKS_PER_CRATE + 3;
    let mut links = Vec::new();
    for i in 0..total {
        let link = closure.join(format!("ban_dirs_home_dir-{i:016x}"));
        if crate::platform::fs::links::create("ban_dirs_home_dir", &link, true).is_err() {
            return; // host cannot create directory symlinks
        }
        links.push(link);
    }

    let report = sweep_default(&paths, now);
    assert_eq!(report.removed, 3, "{report:?}");
    assert_eq!(report.failed, 0, "{report:?}");
    assert_eq!(report.bytes_reclaimed, 0);
    let surviving = links
        .iter()
        .filter(|link| fs::symlink_metadata(link).is_ok())
        .count();
    assert_eq!(surviving, DEFAULT_KEEP_SYMLINKS_PER_CRATE);
    assert!(canonical.join("release").join("liblint.so").is_file());
}

#[test]
fn prune_closure_inner_variants_rejects_linked_or_external_closure_dir() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(tmp.path().join("owned"));
    let root = store_root(&paths);
    fs::create_dir_all(&root).unwrap();
    let external = tmp.path().join("external-closure");
    fs::create_dir_all(&external).unwrap();
    let now = SystemTime::UNIX_EPOCH + 100 * DAY;
    let external_variant = make_inner_variant(
        &external,
        "ban_dirs_home_dir-1111111111111111",
        b"ext",
        now - 20 * DAY,
    );

    let linked_closure = root.join("nightly-2026-11-13-x86_64-unknown-linux-gnu-ffffffffffffffff");
    if crate::platform::fs::links::create(&external.to_string_lossy(), &linked_closure, true)
        .is_err()
    {
        return; // host cannot create directory symlinks
    }

    let linked_res =
        prune_closure_inner_variants(&root, &linked_closure, now, DEFAULT_MAX_AGE, 1, false);
    assert_eq!(linked_res.report.removed, 0);
    assert_eq!(linked_res.report.failed, 1);
    assert!(
        external_variant.is_dir(),
        "linked closure must never be traversed"
    );

    let external_res =
        prune_closure_inner_variants(&root, &external, now, DEFAULT_MAX_AGE, 1, false);
    assert_eq!(external_res.report.removed, 0);
    assert_eq!(external_res.report.failed, 1);
    assert!(
        external_variant.is_dir(),
        "external dir outside root must never be mutated"
    );
}

#[test]
fn prune_closure_inner_variants_accepts_canonical_closure_under_symlinked_ancestor_root() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let real_parent = tmp.path().join("real");
    let paths = SoldrPaths::with_root(real_parent.join("owned"));
    let real_root = store_root(&paths);
    let now = SystemTime::UNIX_EPOCH + 100 * DAY;
    let closure_name = "nightly-2026-11-13-x86_64-unknown-linux-gnu-1234567890abcdef";
    let closure = make_closure(&paths.root, closure_name, now - HOUR);
    let stale_variant = make_inner_variant(
        &closure,
        "ban_dirs_home_dir-1111111111111111",
        b"stale",
        now - 20 * DAY,
    );

    let alias_parent = tmp.path().join("alias");
    if crate::platform::fs::links::create(&real_parent.to_string_lossy(), &alias_parent, true)
        .is_err()
    {
        return; // host cannot create directory symlinks
    }
    // `alias_root` is a real directory under a symlinked ancestor (like
    // `/var/...` on macOS or non-verbatim `C:\...` on Windows), while
    // `canonical_closure` has the canonical prefix.
    let alias_root = alias_parent.join("owned").join("dylint").join("libraries");
    let canonical_closure = closure.canonicalize().unwrap();
    assert_eq!(
        real_root.canonicalize().unwrap(),
        alias_root.canonicalize().unwrap()
    );

    let res = prune_closure_inner_variants(
        &alias_root,
        &canonical_closure,
        now,
        DEFAULT_MAX_AGE,
        2,
        false,
    );
    assert_eq!(res.report.removed, 1, "{res:?}");
    assert_eq!(res.report.failed, 0, "{res:?}");
    assert!(!stale_variant.exists());
}

#[test]
fn interrupted_retirement_removes_only_the_staged_link() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(tmp.path().join("owned"));
    let now = SystemTime::UNIX_EPOCH + 100 * DAY;
    let closure = make_closure(
        &paths.root,
        "nightly-2026-11-13-x86_64-unknown-linux-gnu-909fca1f8b245539",
        now - HOUR,
    );
    let canonical = make_inner_variant(&closure, "ban_dirs_home_dir", &[b'k'; 256], now - HOUR);
    let staged = closure.join(".retiring-ban_dirs_home_dir-1111111111111111-42-0");
    if crate::platform::fs::links::create("ban_dirs_home_dir", &staged, true).is_err() {
        return; // host cannot create directory links
    }
    let report = sweep_default(&paths, now);
    assert!(fs::symlink_metadata(&staged).is_err(), "{report:?}");
    assert!(canonical.is_dir());
    assert_eq!(report.removed, 1);
}

/// soldr#5243 follow-up: crash-orphaned `.retiring-*` directories left behind
/// by interrupted variant migration are reaped under the parent closure lock
/// and `.cargo-lock` probe.
#[test]
fn crash_orphaned_retiring_variant_dirs_are_reaped_inside_surviving_closure() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(tmp.path().join("owned"));
    let now = SystemTime::UNIX_EPOCH + 100 * DAY;

    let closure_name = "nightly-2026-11-13-x86_64-unknown-linux-gnu-909fca1f8b245539";
    let closure = make_closure(&paths.root, closure_name, now - HOUR);
    let canonical = make_inner_variant(&closure, "ban_dirs_home_dir", &[b'k'; 256], now - HOUR);
    let orphan_idle = make_inner_variant(
        &closure,
        ".retiring-ban_dirs_home_dir-1111111111111111-42",
        &[b'r'; 1024],
        now - HOUR,
    );
    let orphan_busy = make_inner_variant(
        &closure,
        ".retiring-ban_dirs_home_dir-2222222222222222-43",
        &[b'b'; 1024],
        now - HOUR,
    );
    let busy_lock = orphan_busy.join("release").join(".cargo-lock");
    fs::write(&busy_lock, b"").unwrap();
    let _busy_guard = try_lock_exclusive_owned(
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(&busy_lock)
            .unwrap(),
    )
    .unwrap();

    let report = sweep_default(&paths, now);
    assert_eq!(report.removed, 1, "{report:?}");
    assert_eq!(report.retained, 1, "{report:?}");
    assert_eq!(report.failed, 0, "{report:?}");
    assert!(report.bytes_reclaimed >= 1024, "{report:?}");
    assert!(canonical.is_dir(), "canonical dir must survive");
    assert!(!orphan_idle.exists(), "idle .retiring-* dir must be reaped");
    assert!(
        orphan_busy.is_dir(),
        "cargo-locked .retiring-* must survive"
    );
}

#[test]
fn held_build_and_artifact_locks_protect_dylint_library_closures_without_target_lock() {
    for kind in [
        cargo_lock::CargoLockKind::BuildLock,
        cargo_lock::CargoLockKind::ArtifactLock,
    ] {
        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(tmp.path().join("owned"));
        let now = SystemTime::UNIX_EPOCH + 100 * DAY;

        let closure_name = "nightly-2026-11-13-x86_64-unknown-linux-gnu-909fca1f8b245540";
        let closure = make_closure(&paths.root, closure_name, now - 10 * DAY);
        let lock_path = closure.join("release").join(kind.file_name());
        fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
        fs::write(&lock_path, b"").unwrap();
        age_tree(&closure, now - 10 * DAY);

        let guard = try_lock_exclusive_owned(
            OpenOptions::new()
                .read(true)
                .write(true)
                .open(&lock_path)
                .unwrap(),
        )
        .unwrap();

        let report = sweep_default(&paths, now);
        assert_eq!(report.removed, 0, "{kind}: {report:?}");
        assert!(closure.is_dir(), "held {kind} must protect dylint closure");

        drop(guard);
        let after = sweep_default(&paths, now);
        assert_eq!(after.removed, 1, "{kind}: {after:?}");
        assert!(!closure.exists(), "unlocked {kind} closure must be evicted");
    }
}
