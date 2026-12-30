//! soldr#3098 regression: a child forked while an extraction worker holds
//! the staged file open for writing must not be able to make the restored
//! file `ETXTBSY` for cargo.
//!
//! Linux-only: the failure is a POSIX fork-inheritance artefact, and the
//! test relies on `pre_exec` to hold a child in its fork-to-exec window.

use super::*;
use std::sync::mpsc;
use std::time::Duration;

/// Sentinel in the restored file's name so the process-global hook only
/// fires for this test's entry (other extraction tests may share the
/// binary under plain `cargo test`).
const PROBE_NAME: &str = "etxtbsy-probe-3098";

/// How long the forked child lingers between fork and exec. The exec of
/// the restored file happens well inside this window.
const CHILD_PRE_EXEC_HOLD: Duration = Duration::from_millis(500);

fn archive_with_executable(root: &Path) -> (PathBuf, PathBuf) {
    let cache = root.join("cache");
    std::fs::create_dir_all(&cache).unwrap();
    // A script is enough: `execve` applies the ETXTBSY check to the file it
    // opens before binfmt_script hands off to the interpreter, and unlike a
    // copied system binary it does not care what argv[0] it runs under.
    let exe = cache.join(PROBE_NAME);
    std::fs::write(&exe, b"#!/bin/sh\nexit 0\n").unwrap();
    crate::platform::fs::permissions::restore_mode(&exe, Some(0o755)).unwrap();

    let archive = root.join("probe.tar.zst");
    save(&SaveOptions {
        workspace: None,
        cache_dir: Some(&cache),
        out: &archive,
        zstd_level: 1,
        threads: None,
        mtimes_only: false,
        profile: SaveProfile::Full,
    })
    .unwrap();
    let restore = root.join("restore");
    (archive, restore)
}

/// Pause the extraction worker while the staged file is open for write,
/// fork a child that lingers before exec while the worker is paused (from
/// another thread, through the shared spawn guard exactly as soldr's spawn
/// funnels do), resume, then `execve` the restored file.
///
/// Without the exclusive guard in `extract_one`, the child is forked while
/// the write descriptor exists, inherits it, and the exec fails with
/// `Text file busy` (verified RED by removing the guard). With it, the
/// spawn blocks until the descriptor is closed, so the child never holds
/// it and the exec succeeds.
#[test]
fn child_forked_during_staged_write_cannot_make_the_restored_file_busy() {
    restored_file_runs_after_a_fork_during_its_staged_write(true);
}

/// soldr#3350: the spawn guard only excludes spawns that take it. The daemon
/// shares its process with embedded zccache and libraries that fork under
/// their own lock or none; such a child inherits the staged write descriptor
/// across the rename. `load` must still return only once no process holds
/// a restored executable open for writing.
#[test]
fn a_fork_outside_the_spawn_guard_cannot_make_the_restored_file_busy() {
    restored_file_runs_after_a_fork_during_its_staged_write(false);
}

/// Both tests drive the one process-global extraction hook and probe name.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn restored_file_runs_after_a_fork_during_its_staged_write(spawn_guard: bool) {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    // The fork-to-exec window this test drives is a Unix mechanism; the
    // platform boundary (#2493) forbids a `cfg` here, so gate at runtime.
    if crate::platform::host::facts::os() != crate::platform::host::facts::HostOs::Linux {
        return;
    }
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let (archive, restore) = archive_with_executable(root.path());

    let (opened_tx, opened_rx) = mpsc::channel::<()>();
    let (resume_tx, resume_rx) = mpsc::channel::<()>();
    let resume_rx = std::sync::Mutex::new(resume_rx);
    *extract_test_hooks::HOOK.lock() = Some(std::sync::Arc::new(move |staged: &Path| {
        if !staged.to_string_lossy().contains(PROBE_NAME) {
            return;
        }
        let _ = opened_tx.send(());
        let _ = resume_rx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .recv_timeout(Duration::from_secs(30));
    }));

    let loader = {
        let archive = archive.clone();
        let restore = restore.clone();
        std::thread::spawn(move || {
            load(&LoadOptions {
                archive: &archive,
                cache_dir: Some(&restore),
                workspace: None,
                threads: Some(2),
                mtimes_only: false,
                profile_extract: false,
                auto_defender_exclude: false,
            })
        })
    };

    opened_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("extraction worker must reach the staged write with the file open");

    // The worker is now parked with a write descriptor open on the staged
    // inode. Fork a child through the same funnel soldr's spawns use; hold
    // it between fork and exec so any inherited descriptor stays alive.
    let (spawner_started_tx, spawner_started_rx) = mpsc::channel::<()>();
    let spawner = std::thread::spawn(move || {
        let mut command = std::process::Command::new("sh");
        command.args(["-c", ":"]);
        let _ = spawner_started_tx.send(());
        crate::platform::process::spawn::spawn_holding_fork_window(
            &mut command,
            CHILD_PRE_EXEC_HOLD,
            spawn_guard,
        )
        .expect("fork the lingering child")
    });

    spawner_started_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("spawner thread must start");
    // Give the now-running spawner thread a brief moment to enter the guard
    // (guarded: blocks; unguarded: forks while the descriptor is open) before
    // releasing the extraction worker.
    std::thread::sleep(Duration::from_millis(100));
    let _ = resume_tx.send(());

    let report = loader.join().unwrap().expect("load must succeed");
    assert_eq!(report.cache_files_restored, 1);
    *extract_test_hooks::HOOK.lock() = None;

    // The published path exists; the only question is whether some child
    // still holds its inode open for writing.
    let restored = restore.join(PROBE_NAME);
    let status = std::process::Command::new(&restored).status();
    let mut child = spawner.join().unwrap();
    let _ = child.wait();
    let status = status.unwrap_or_else(|e| {
        panic!("exec of the restored file must not fail (ETXTBSY = soldr#3098 race): {e}")
    });
    assert!(status.success(), "restored script must exit 0: {status:?}");
}

/// soldr#4767 regression: when one extraction worker finishes much later than
/// its siblings (e.g. >60s `HELPER_JOIN` on slow storage or queued behind
/// `manifest_for_replay`), `ExtractDispatch` must still join monotonically and
/// return cleanly instead of losing barrier quorum and hanging for 24h.
#[test]
fn straggler_worker_does_not_deadlock_load_shutdown() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let ws = root.path().join("ws");
    let cache = root.path().join("cache");
    let restore = root.path().join("restore");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::create_dir_all(&cache).unwrap();
    std::fs::write(ws.join("src/a.rs"), b"pub fn a() -> u32 { 1 }\n").unwrap();
    std::fs::write(ws.join("src/b.rs"), b"pub fn b() -> u32 { 2 }\n").unwrap();
    std::fs::write(cache.join("fast.bin"), b"fast payload").unwrap();
    std::fs::write(cache.join("straggler.bin"), b"slow payload").unwrap();

    let archive = root.path().join("straggler.tar.zst");
    save(&SaveOptions {
        workspace: Some(&ws),
        cache_dir: Some(&cache),
        out: &archive,
        zstd_level: 1,
        threads: Some(2),
        mtimes_only: false,
        profile: SaveProfile::Full,
    })
    .unwrap();

    // Park whichever worker publishes first, regardless of archive order.
    // The #3098 staged-file hook holds the process-wide spawn/write lock:
    // waiting there would prevent the sibling from ever opening its file.
    let (fast_done_tx, fast_done_rx) = mpsc::channel();
    let (straggler_entered_tx, straggler_entered_rx) = mpsc::channel();
    let (straggler_release_tx, straggler_release_rx) = mpsc::channel::<()>();
    let straggler_release_rx = std::sync::Mutex::new(straggler_release_rx);
    let first = std::sync::atomic::AtomicBool::new(true);
    let after_extract: extract_test_hooks::Hook = Arc::new(move |_| {
        let worker = std::thread::current().id();
        if first.swap(false, Ordering::Relaxed) {
            straggler_entered_tx.send(worker).unwrap();
            straggler_release_rx
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .recv_timeout(Duration::from_secs(30))
                .expect("first worker must remain parked until the sibling finishes");
        } else {
            fast_done_tx.send(worker).unwrap();
        }
    });

    let (done_tx, done_rx) = mpsc::channel();
    let archive_clone = archive.clone();
    let restore_clone = restore.clone();
    let ws_clone = ws.clone();
    let loader = std::thread::spawn(move || {
        let opts = LoadOptions {
            archive: &archive_clone,
            cache_dir: Some(&restore_clone),
            workspace: Some(&ws_clone),
            threads: Some(2),
            mtimes_only: false,
            profile_extract: false,
            auto_defender_exclude: false,
        };
        let _ = done_tx.send(load_inner(&opts, None, Some(&after_extract)));
    });

    let parked = straggler_entered_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("straggler worker must reach its hook");
    let sibling = fast_done_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("fast sibling worker must finish while straggler is parked");
    assert_ne!(parked, sibling);
    straggler_release_tx.send(()).unwrap();

    let outcome = done_rx.recv_timeout(Duration::from_secs(30));

    let report = outcome
        .expect("soldr#4767 deadlock: load() hung past 30s after straggler worker finished")
        .expect("load() must succeed");
    loader.join().unwrap();
    assert_eq!(report.cache_files_restored, 2);
    assert_eq!(report.source_files_in_manifest, 2);
    assert_eq!(
        std::fs::read(restore.join("fast.bin")).unwrap(),
        b"fast payload"
    );
    assert_eq!(
        std::fs::read(restore.join("straggler.bin")).unwrap(),
        b"slow payload"
    );
}

/// soldr#4767 regression: `threads: Some(1)` with both workspace mtime replay
/// and >64 cache files (exceeding the bounded channel depth) must never
/// oversubscribe a 1-thread rayon pool or stall.
#[test]
fn single_thread_load_with_workspace_replay_and_backpressure_completes() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let ws = root.path().join("ws");
    let cache = root.path().join("cache");
    let restore = root.path().join("restore");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::create_dir_all(&cache).unwrap();
    for i in 0..16 {
        std::fs::write(
            ws.join(format!("src/f{i}.rs")),
            format!("pub const X{i}: u32 = {i};\n"),
        )
        .unwrap();
    }
    for i in 0..80 {
        std::fs::write(
            cache.join(format!("item-{i:03}.bin")),
            format!("payload-{i}"),
        )
        .unwrap();
    }

    let archive = root.path().join("single-thread.tar.zst");
    save(&SaveOptions {
        workspace: Some(&ws),
        cache_dir: Some(&cache),
        out: &archive,
        zstd_level: 1,
        threads: Some(2),
        mtimes_only: false,
        profile: SaveProfile::Full,
    })
    .unwrap();

    let opts = LoadOptions {
        archive: &archive,
        cache_dir: Some(&restore),
        workspace: Some(&ws),
        threads: Some(1),
        mtimes_only: false,
        profile_extract: false,
        auto_defender_exclude: false,
    };
    let report = load_inner(&opts, None, None)
        .expect("single-thread load with workspace replay must succeed");
    assert_eq!(report.cache_files_restored, 80);
    assert_eq!(report.source_files_in_manifest, 16);
}
