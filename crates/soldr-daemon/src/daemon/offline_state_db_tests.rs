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
    let waiting = crate::daemon::lifecycle::announce_waiting(&paths).expect("announce");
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
