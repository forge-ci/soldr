//! soldr#5310: offline maintenance gives way to a daemon waiting for the root.

use super::*;
use crate::daemon::db::{Event, EventKind};

fn root_with_waiting_daemon(
    temp: &kernal_api::fs::TemporaryDirectory,
) -> (
    SoldrPaths,
    RootOwnershipGuard,
    kernal_api::platform::fs::OwnedFileLock,
) {
    let paths = SoldrPaths::with_root(temp.path().join("root"));
    let owner = RootOwnershipGuard::try_acquire(&paths)
        .expect("io ok")
        .expect("free root");
    let waiting =
        crate::daemon::lifecycle::root_offline::announce_waiting(&paths).expect("announce");
    (paths, owner, waiting)
}

fn age(path: &std::path::Path) {
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(90 * 86_400);
    let old = kernal_api::fs::FileTime::from_system_time(old);
    kernal_api::fs::set_file_mtime(path, old).expect("mtime");
}

#[test]
fn cook_eviction_gives_way() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let (paths, owner, _waiting) = root_with_waiting_daemon(&temp);
    let dir = crate::cache_lib::cook_archive::cook_cache_dir(&paths);
    std::fs::create_dir_all(&dir).expect("cook dir");
    let quarantined = dir.join("x.tar.zst.quarantine");
    std::fs::write(&quarantined, b"x").expect("write");
    age(&quarantined);
    let config = CookConfig {
        max_age_days: 1,
        ..CookConfig::default()
    };
    cook_evict_pass(owner.state_db_proof(), &paths, &config);
    assert!(quarantined.is_file(), "evicted while a daemon waited");
}

#[test]
fn history_sweep_gives_way() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let (paths, owner, _waiting) = root_with_waiting_daemon(&temp);
    let archive = crate::daemon::history_gc::history_root(&paths).join("1");
    std::fs::create_dir_all(&archive).expect("archive");
    std::fs::write(archive.join("payload"), b"x").expect("write");
    crate::daemon::history_gc::mark_history_complete(&archive).expect("complete");
    let options = HistoryGcOptions {
        now: std::time::SystemTime::now() + std::time::Duration::from_secs(400 * 86_400),
        max_age: std::time::Duration::from_secs(86_400),
        max_bytes: 0,
        migrate_pre_redaction: false,
    };
    history_gc_sweep(
        owner.state_db_proof(),
        &paths,
        &crate::cache_lib::builds_db(&paths),
        &options,
    );
    assert!(archive.is_dir(), "removed while a daemon waited");
}

#[test]
fn event_prune_gives_way() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let (paths, owner, waiting) = root_with_waiting_daemon(&temp);
    let events = crate::cache_lib::events_db(&paths);
    db::append_event(
        &events,
        &Event {
            ts_ms: 1,
            session_id: Some(1),
            kind: EventKind::CompileEnd,
            crate_name: None,
            duration_us: None,
            target_dir: None,
            exit_code: None,
        },
    )
    .expect("seed");
    let prune =
        || prune_events_older_than(owner.state_db_proof(), &paths, &events, 1_000).expect("prune");
    assert_eq!(prune(), 0, "pruned while a daemon waited");
    drop(waiting);
    assert_eq!(prune(), 1);
}

/// Three complete archives of one byte each under `history_root`.
fn three_archives(paths: &SoldrPaths) -> Vec<std::path::PathBuf> {
    (1..=3)
        .map(|id| {
            let archive = history_gc::history_root(paths).join(id.to_string());
            std::fs::create_dir_all(&archive).expect("archive");
            std::fs::write(archive.join("payload"), b"x").expect("write");
            history_gc::mark_history_complete(&archive).expect("complete");
            archive
        })
        .collect()
}

fn evict_everything() -> HistoryGcOptions {
    HistoryGcOptions {
        now: std::time::SystemTime::now() + std::time::Duration::from_secs(400 * 86_400),
        max_age: std::time::Duration::from_secs(86_400),
        max_bytes: 0,
        migrate_pre_redaction: false,
    }
}

/// A daemon waits during the first size walk and gives up before the next.
#[test]
fn a_sweep_that_gave_way_while_sizing_removes_nothing() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().join("root"));
    let archives = three_archives(&paths);
    let waiting = std::cell::RefCell::new(None);
    let asked = std::cell::Cell::new(0);
    let give_way = || {
        asked.set(asked.get() + 1);
        if asked.get() == 1 {
            *waiting.borrow_mut() =
                crate::daemon::lifecycle::root_offline::announce_waiting(&paths);
        } else {
            waiting.borrow_mut().take();
        }
        OfflineRootGuard::daemon_is_waiting(&paths)
    };
    history_gc::sweep_yielding(
        &paths,
        &crate::cache_lib::builds_db(&paths),
        &evict_everything(),
        &give_way,
    );
    assert!(archives.iter().all(|archive| archive.is_dir()));
}

/// A daemon arrives after the first removal: the sweep stops there, and what it
/// left is not an error.
#[test]
fn a_sweep_stops_at_the_first_yield_while_removing() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().join("root"));
    let archives = three_archives(&paths);
    let waiting = std::cell::RefCell::new(None);
    let give_way = || {
        if waiting.borrow().is_none() && archives.iter().any(|archive| !archive.is_dir()) {
            *waiting.borrow_mut() =
                crate::daemon::lifecycle::root_offline::announce_waiting(&paths);
        }
        OfflineRootGuard::daemon_is_waiting(&paths)
    };
    let report = history_gc::sweep_yielding(
        &paths,
        &crate::cache_lib::builds_db(&paths),
        &evict_everything(),
        &give_way,
    );
    assert_eq!(report.failed, 0, "{report:?}");
    assert_eq!(
        archives.iter().filter(|archive| archive.is_dir()).count(),
        2,
        "{report:?}"
    );
}

#[test]
fn history_cap_sizes_archives_without_the_root_lock() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().join("root"));
    three_archives(&paths);
    let walks = std::rc::Rc::new(std::cell::Cell::new((0, 0)));
    let seen = walks.clone();
    let probe = paths.clone();
    let report = crate::daemon::test_point::with(
        move |point| {
            if point == "history_sizing" {
                let free = RootOwnershipGuard::try_acquire(&probe)
                    .expect("probe")
                    .is_some();
                let (all, held) = seen.get();
                seen.set((all + 1, held + u32::from(!free)));
            }
        },
        || {
            enforce_history_cap(
                &paths,
                &crate::cache_lib::builds_db(&paths),
                &evict_everything(),
            )
        },
    );
    assert!(report.is_some());
    let (all, held) = walks.get();
    assert_eq!((all, held), (3, 0), "sized with the root held");
}

fn seed_events(db_path: &DbPath<EventsDomain>, count: usize) {
    let db = db::open_events_handle(db_path).expect("open");
    for _ in 0..count {
        db::append_event_in(
            &db,
            &Event {
                ts_ms: 1,
                session_id: Some(1),
                kind: EventKind::CompileEnd,
                crate_name: None,
                duration_us: None,
                target_dir: None,
                exit_code: None,
            },
        )
        .expect("seed");
    }
}

fn event_count(db_path: &DbPath<EventsDomain>) -> i64 {
    db::open_events_handle(db_path)
        .expect("open")
        .query_row("SELECT COUNT(*) FROM daemon_events", [], |row| row.get(0))
        .expect("count")
}

#[test]
fn event_prune_goes_past_one_chunk() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().join("root"));
    let owner = RootOwnershipGuard::try_acquire(&paths)
        .expect("io ok")
        .expect("free root");
    let events = crate::cache_lib::events_db(&paths);
    let count = crate::daemon::db_prune::DEFAULT_EVENT_PURGE_CHUNK + 1;
    seed_events(&events, count);
    prune_events_older_than(owner.state_db_proof(), &paths, &events, 1_000).expect("prune");
    assert_eq!(event_count(&events), 0);
}

#[test]
fn event_prune_stops_between_chunks_for_a_daemon() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().join("root"));
    let owner = RootOwnershipGuard::try_acquire(&paths)
        .expect("io ok")
        .expect("free root");
    let events = crate::cache_lib::events_db(&paths);
    let total = crate::daemon::db_prune::DEFAULT_EVENT_PURGE_CHUNK + 1;
    seed_events(&events, total);
    let arriving = paths.clone();
    let mut waiting = None;
    let chunks_seen = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let chunks_seen_hook = std::sync::Arc::clone(&chunks_seen);
    let removed = crate::daemon::test_point::with(
        move |point| {
            if point == "event_chunk" {
                chunks_seen_hook.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                waiting = crate::daemon::lifecycle::root_offline::announce_waiting(&arriving);
            }
            let _ = &waiting;
        },
        || prune_events_older_than(owner.state_db_proof(), &paths, &events, 1_000).expect("prune"),
    );
    // One bounded tick deletes at least one sub-chunk and at most one full chunk
    // (it may yield early when DEFAULT_IDLE_PURGE_BUDGET elapses under CPU load),
    // then stops before starting a second chunk once a daemon announces waiting.
    assert_eq!(
        chunks_seen.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "prune must stop after the first chunk once a daemon is waiting"
    );
    let sub_chunk = crate::daemon::db_prune::DEFAULT_EVENT_SUB_CHUNK as u64;
    let max_chunk = crate::daemon::db_prune::DEFAULT_EVENT_PURGE_CHUNK as u64;
    assert!(
        (sub_chunk..=max_chunk).contains(&removed),
        "expected first chunk to remove between {sub_chunk} and {max_chunk} rows, got {removed}"
    );
    assert_eq!(
        removed % sub_chunk,
        0,
        "expected sub-chunk multiple removed before stopping, got {removed}"
    );
    let remaining = event_count(&events);
    assert_eq!(remaining, (total as u64 - removed) as i64);
    assert!(remaining >= 1);
}
