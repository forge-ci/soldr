use super::*;
use std::time::{Duration, SystemTime};

fn tmp() -> kernal_api::fs::TemporaryDirectory {
    kernal_api::fs::TemporaryDirectory::new().expect("temp dir")
}

/// A minimal complete root: state DB + `cache/`.
fn seed_root(dir: &Path) {
    std::fs::create_dir_all(dir.join("cache")).unwrap();
    std::fs::write(dir.join("state.sqlite3"), b"db").unwrap();
    // Some build has leased on this host before.
    drop(crate::cache_lib::artifact_lease::acquire_use(dir).expect("lease"));
}

fn set_mtime(path: &Path, time: SystemTime) {
    let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    file.set_modified(time).unwrap();
}

fn age_tree(root: &Path, time: SystemTime) {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                stack.push(path);
            } else {
                set_mtime(&path, time);
            }
        }
    }
}

fn ctx(home: &Path, temp: &Path, scratch: &Path) -> ScanContext {
    ScanContext {
        default_root: home.join(".soldr"),
        protected: Vec::new(),
        temp_dirs: vec![temp.to_path_buf()],
        scratch_dirs: vec![scratch.to_path_buf()],
        idle: Duration::from_secs(24 * 60 * 60),
    }
}

fn days_ago(days: u64) -> SystemTime {
    SystemTime::now() - Duration::from_secs(days * 24 * 60 * 60)
}

#[test]
fn root_marker_needs_state_and_cache_or_version_dir() {
    let dir = tmp();
    let root = dir.path().join("r");
    std::fs::create_dir_all(&root).unwrap();
    assert!(!looks_like_root(&root));
    std::fs::write(root.join("daemon-bringup.jsonl"), b"").unwrap();
    assert!(!looks_like_root(&root), "a journal alone is not a root");
    std::fs::create_dir_all(root.join("v0.9.67")).unwrap();
    assert!(looks_like_root(&root));
}

#[test]
fn idle_scan_ignores_hardlinked_files_renewed_in_place() {
    let dir = tmp();
    let root = dir.path().join("root");
    seed_root(&root);
    let store = dir.path().join("store-object");
    std::fs::write(&store, b"manifest").unwrap();
    age_tree(&root, days_ago(3));
    let linked = root.join("cache").join("multirust-channel-manifest.toml");
    std::fs::hard_link(&store, &linked).unwrap();
    // The shared inode is rewritten in place "now" (the 05:15 bump).
    set_mtime(&store, SystemTime::now());
    let cutoff = days_ago(1);
    let reports_links =
        crate::platform::fs::identity::hardlink_identity(&std::fs::metadata(&linked).unwrap())
            .is_some();
    if reports_links {
        assert!(matches!(
            idle_scan(&root, cutoff, 1000),
            IdleScan::Idle(Some(_))
        ));
    }
    // A single-name file written now makes the root fresh.
    std::fs::write(root.join("cache").join("fresh"), b"x").unwrap();
    assert_eq!(idle_scan(&root, cutoff, 1000), IdleScan::Fresh);
}

#[test]
fn idle_scan_reports_truncation_instead_of_guessing() {
    let dir = tmp();
    let root = dir.path().join("root");
    seed_root(&root);
    for i in 0..5 {
        std::fs::write(root.join(format!("f{i}")), b"x").unwrap();
    }
    age_tree(&root, days_ago(3));
    assert_eq!(idle_scan(&root, days_ago(1), 3), IdleScan::Truncated);
}

#[test]
fn discovery_finds_temp_scratch_and_scope_roots_but_not_protected_ones() {
    let dir = tmp();
    let home = dir.path().join("home");
    let temp = dir.path().join("temp");
    let scratch = dir.path().join("scratch");
    let default_root = home.join(".soldr");
    seed_root(&default_root);
    let scope = default_root.join("scopes").join("wt-1");
    std::fs::create_dir_all(scope.join("cache")).unwrap();
    let temp_root = temp.join("soldr-4743");
    seed_root(&temp_root);
    let not_soldr = temp.join("other-root");
    seed_root(&not_soldr);
    let deep = scratch.join("claude-1000/s/sess/scratchpad/4777/root-k");
    seed_root(&deep);
    let in_target = scratch.join("proj/target/root");
    seed_root(&in_target);
    let protected = scratch.join("mine");
    seed_root(&protected);

    let mut context = ctx(&home, &temp, &scratch);
    context.protected.push(protected.join("cache"));
    let found: Vec<PathBuf> = collect_candidates(&context)
        .into_iter()
        .map(|c| {
            assert!(
                c.auto_eligible,
                "{} should be auto-eligible",
                c.path.display()
            );
            c.path
        })
        .collect();
    let has = |p: &Path| found.contains(&canonical(p));
    assert!(has(&scope), "{found:?}");
    assert!(has(&temp_root), "{found:?}");
    assert!(has(&deep), "{found:?}");
    assert!(!has(&not_soldr), "only soldr-* temp entries are considered");
    assert!(!has(&in_target), "target trees are not walked");
    assert!(
        !has(&protected),
        "a root holding a protected path is never a candidate"
    );
    assert!(!has(&default_root));
}

#[test]
fn registered_roots_outside_scratch_are_reported_but_never_auto_reclaimed() {
    let dir = tmp();
    let home = dir.path().join("home");
    let default_root = home.join(".soldr");
    seed_root(&default_root);
    let persistent = dir.path().join("ci-cache");
    seed_root(&persistent);
    root_registry::note_root_use_in(&default_root, &persistent, days_ago(5));
    age_tree(&persistent, days_ago(5));
    let context = ctx(&home, &dir.path().join("t"), &dir.path().join("s"));

    let rows = run_pass(&context, SystemTime::now(), true, true);
    let row = rows
        .iter()
        .find(|r| r.path == canonical(&persistent))
        .expect("registered root listed");
    assert_eq!(row.source, RootSource::Registered);
    assert!(!row.auto_eligible);
    assert!(!row.reclaimed);
    assert!(persistent.is_dir(), "the auto pass must not delete it");
}

#[test]
fn idle_unreferenced_scratch_root_is_reclaimed_and_fresh_one_kept() {
    let dir = tmp();
    let home = dir.path().join("home");
    let scratch = dir.path().join("scratch");
    seed_root(&home.join(".soldr"));
    let stale = scratch.join("sess/scratchpad/root-old");
    let fresh = scratch.join("sess/scratchpad/root-new");
    seed_root(&stale);
    seed_root(&fresh);
    age_tree(&stale, days_ago(3));
    root_registry::note_root_use_in(&home.join(".soldr"), &stale, days_ago(3));
    let context = ctx(&home, &dir.path().join("t"), &scratch);

    let report = run_pass(&context, SystemTime::now(), false, true);
    let verdict = |p: &Path| {
        report
            .iter()
            .find(|r| r.path == canonical(p))
            .map(|r| r.verdict.clone())
    };
    assert_eq!(verdict(&fresh), Some(Verdict::RecentlyUsed));
    assert_eq!(verdict(&stale), Some(Verdict::Reclaimable));
    assert!(stale.is_dir(), "report mode deletes nothing");

    let rows = run_pass(&context, SystemTime::now(), true, true);
    assert!(rows
        .iter()
        .any(|r| r.reclaimed && r.path == canonical(&stale)));
    assert!(!stale.exists());
    assert!(fresh.is_dir());
    assert!(
        root_registry::list_records(&home.join(".soldr")).is_empty(),
        "the reclaimed root's record is dropped"
    );
    let leftovers: Vec<_> = std::fs::read_dir(stale.parent().unwrap())
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(RECLAIM_PREFIX))
        .collect();
    assert!(leftovers.is_empty());
}

#[test]
fn a_fresh_registry_stamp_keeps_a_root_whose_files_look_old() {
    let dir = tmp();
    let home = dir.path().join("home");
    let scratch = dir.path().join("scratch");
    seed_root(&home.join(".soldr"));
    let root = scratch.join("root");
    seed_root(&root);
    age_tree(&root, days_ago(3));
    root_registry::note_root_use_in(&home.join(".soldr"), &root, SystemTime::now());
    let context = ctx(&home, &dir.path().join("t"), &scratch);
    let rows = run_pass(&context, SystemTime::now(), true, true);
    let row = rows.iter().find(|r| r.path == canonical(&root)).unwrap();
    assert_eq!(row.verdict, Verdict::RecentlyUsed);
    assert!(root.is_dir());
}

#[test]
fn environ_selecting_the_root_or_scope_is_a_reference() {
    let root = Path::new("/x/.soldr/scopes/wt-1");
    let env = b"PATH=/bin\0SOLDR_CACHE_DIR=/x/.soldr/scopes/wt-1/\0";
    assert!(environ_references(env, root, None));
    assert!(!environ_references(
        b"SOLDR_CACHE_DIR=/x/other\0",
        root,
        None
    ));
    assert!(environ_references(
        b"SOLDR_SCOPE=wt-1\0",
        root,
        Some("wt-1")
    ));
    assert!(!environ_references(
        b"SOLDR_SCOPE=wt-2\0",
        root,
        Some("wt-1")
    ));
    assert!(!environ_references(b"SOLDR_CACHE_DIR=\0", root, None));
}

#[test]
fn registry_skips_default_root_and_rate_limits_refresh() {
    let dir = tmp();
    let default_root = dir.path().join(".soldr");
    let private = dir.path().join("private");
    std::fs::create_dir_all(&private).unwrap();
    // No default root yet: nothing is created.
    root_registry::note_root_use_in(&default_root, &private, SystemTime::now());
    assert!(!default_root.exists());

    std::fs::create_dir_all(&default_root).unwrap();
    root_registry::note_root_use_in(&default_root, &default_root, SystemTime::now());
    root_registry::note_root_use_in(
        &default_root,
        &default_root.join("scopes").join("a"),
        SystemTime::now(),
    );
    assert!(root_registry::list_records(&default_root).is_empty());

    let first = SystemTime::now();
    root_registry::note_root_use_in(&default_root, &private, first);
    let records = root_registry::list_records(&default_root);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].1.path, canonical(&private));
    let created = records[0].1.created_ms;
    // Within the refresh window the record is not rewritten.
    root_registry::note_root_use_in(&default_root, &private, first + Duration::from_secs(60));
    assert_eq!(
        root_registry::list_records(&default_root)[0].1,
        records[0].1
    );
    // Past it, last_used moves and created_ms is kept.
    let later = first + Duration::from_secs(2 * 60 * 60);
    root_registry::note_root_use_in(&default_root, &private, later);
    let updated = &root_registry::list_records(&default_root)[0].1;
    assert_eq!(updated.created_ms, created);
    assert_eq!(updated.last_used_ms, root_registry::unix_ms(later));
}

/// Purge one old scratch root, with `at` run at each named step.
fn purge_old_root(at: impl FnMut(&str, &Path, &Path) + 'static) -> (PathBuf, Vec<RootReport>) {
    let dir = tmp();
    let home = dir.path().join("home");
    let scratch = dir.path().join("scratch");
    seed_root(&home.join(".soldr"));
    let root = scratch.join("root");
    seed_root(&root);
    age_tree(&root, days_ago(3));
    let root = canonical(&root);
    let context = ctx(&home, &dir.path().join("t"), &scratch);
    let (default_root, watched) = (home.join(".soldr"), root.clone());
    let mut at = at;
    let rows = super::super::reclaim_remove::observe::with_steps(
        move |step| at(step, &watched, &default_root),
        || run_pass(&context, SystemTime::now(), true, false),
    );
    let kept = root.join("state.sqlite3").exists();
    let outcome = (PathBuf::from(if kept { "kept" } else { "removed" }), rows);
    drop(dir);
    outcome
}

/// A build takes and drops its lease after the root was judged idle.
#[test]
fn a_build_since_the_judgement_keeps_an_orphan_root() {
    let (outcome, rows) = purge_old_root(|step, root, _| {
        if step == "checking" {
            let paths = SoldrPaths::with_root(root.to_path_buf());
            drop(
                crate::cache_lib::build_active::BuildActivityLease::acquire(&paths, 1)
                    .expect("lease"),
            );
        }
    });
    assert_eq!(outcome, Path::new("kept"), "{rows:?}");
}

/// A front door stamps the registry after the root was judged idle.
#[test]
fn a_registry_stamp_since_the_judgement_keeps_an_orphan_root() {
    let (outcome, rows) = purge_old_root(|step, root, default_root| {
        if step == "checking" {
            root_registry::note_root_use_in(default_root, root, SystemTime::now());
        }
    });
    assert_eq!(outcome, Path::new("kept"), "{rows:?}");
}

#[test]
fn builds_are_shut_out_of_an_orphan_root_while_it_is_moved() {
    let held = std::rc::Rc::new(std::cell::Cell::new(None));
    let seen = held.clone();
    let (outcome, rows) = purge_old_root(move |step, root, _| {
        if step == "committing" {
            let paths = SoldrPaths::with_root(root.to_path_buf());
            let shut_out = crate::cache_lib::build_active::MaintenanceLease::try_acquire(&paths)
                .expect("probe")
                .is_none();
            seen.set(Some(shut_out));
        }
    });
    assert_eq!(held.get(), Some(true), "{rows:?}");
    assert_eq!(outcome, Path::new("removed"), "{rows:?}");
}

#[test]
fn a_daemon_waiting_at_the_commit_keeps_an_orphan_root() {
    let daemon = std::rc::Rc::new(std::cell::RefCell::new(None));
    let started = daemon.clone();
    let (outcome, rows) = purge_old_root(move |step, root, _| {
        if step != "committing" {
            return;
        }
        let paths = SoldrPaths::with_root(root.to_path_buf());
        let owned = paths.clone();
        let thread = std::thread::spawn(move || {
            crate::daemon::lifecycle::RootOwnershipGuard::acquire_with_grace(
                &owned,
                Duration::from_secs(30),
                Duration::from_millis(5),
                || None,
            )
            .expect("root io")
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while !thread.is_finished()
            && !crate::daemon::lifecycle::OfflineRootGuard::daemon_is_waiting(&paths)
        {
            assert!(std::time::Instant::now() < deadline, "daemon never arrived");
            std::thread::yield_now();
        }
        *started.borrow_mut() = Some(thread);
    });
    // Join before the temporary tree is inspected further.
    let outcome_of_daemon = daemon
        .borrow_mut()
        .take()
        .map(std::thread::JoinHandle::join);
    assert!(outcome_of_daemon.is_some());
    assert_eq!(outcome, Path::new("kept"), "{rows:?}");
}
