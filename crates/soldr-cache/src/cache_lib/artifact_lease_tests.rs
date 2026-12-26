use super::*;
use crate::cache_lib::build_active::{BuildActivityLease, MaintenanceLease, TargetLeases};
use crate::cache_lib::target_lease::{
    delete_target, delete_target_closing, try_lock_target_for_gc, BuildsInRoot, TargetBuildLease,
    TargetBusyReason, TargetGcLockOutcome,
};
use crate::cache_lib::target_lease::{lock_root_for_deletion, UNDECLARED_BUILD_REASON};
use crate::core::{CommandEnvExt as _, SoldrPaths};
use kernal_api::platform::fs::try_lock_exclusive_owned;
use soldr_core::test_util::ScopedEnv;
use std::cell::Cell;
use std::io::{BufRead as _, BufReader};
use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Markers that turn the ignored helper test into a lease holder, or into a
/// deleter that stops between the rename and the removal.
const HOLDER_MARKER: &str = "artifact-lease-holder";
const DELETER_MARKER: &str = "artifact-lease-deleter";
const HOLDER_READY: &str = "artifact-lease-held";

/// A private lease directory, also selected through the environment so that
/// everything resolving [`LeaseDirectory::host`] stays inside the fixture.
struct Fixture {
    books: LeaseDirectory,
    target: PathBuf,
    temp: kernal_api::fs::TemporaryDirectory,
    _env: ScopedEnv,
    _serial: MutexGuard<'static, ()>,
}

impl Fixture {
    fn new() -> Self {
        static SERIAL: Mutex<()> = Mutex::new(());
        let serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let base = temp.path().join("books");
        let env = ScopedEnv::set(EnvKey::SoldrArtifactLeaseDir, &base);
        let books = LeaseDirectory::host().unwrap();
        assert!(books.path().starts_with(&base));
        // Some user has leased on this host before: a deleter never creates it.
        fs::create_dir_all(books.path()).unwrap();
        let target = temp.path().join("checkout").join("target");
        fs::create_dir_all(target.join("debug")).unwrap();
        fs::write(target.join("debug").join("unit"), "old").unwrap();
        Self {
            books,
            target,
            temp,
            _env: env,
            _serial: serial,
        }
    }

    fn roots(&self) -> (SoldrPaths, SoldrPaths) {
        (
            SoldrPaths::with_root(self.temp.path().join("root-a")),
            SoldrPaths::with_root(self.temp.path().join("root-b")),
        )
    }

    fn delete(&self) -> DeleteOutcome {
        self.books
            .delete_artifact(&self.target, |_| Ok(Recheck::Delete(())))
    }

    fn leftovers(&self) -> usize {
        fs::read_dir(self.target.parent().unwrap())
            .unwrap()
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(STAGING_PREFIX)
            })
            .count()
    }
}

#[test]
fn an_idle_artifact_is_deleted_and_its_lock_file_stays() {
    let fx = Fixture::new();
    let lock = fx.books.lock_path(&fx.target).unwrap();

    assert_eq!(fx.delete(), DeleteOutcome::Deleted);

    assert!(!fx.target.exists());
    assert_eq!(fx.leftovers(), 0);
    assert!(lock.is_file(), "lock files are never unlinked");
    assert_eq!(fx.delete(), DeleteOutcome::Missing);
}

#[test]
fn a_build_under_another_root_blocks_deletion() {
    let fx = Fixture::new();
    let (root_a, root_b) = fx.roots();
    let build = TargetBuildLease::acquire(&root_a, &fx.target).unwrap();

    assert!(matches!(
        try_lock_target_for_gc(&root_b, &fx.target).unwrap(),
        TargetGcLockOutcome::Busy(TargetBusyReason::TargetLeaseHeld)
    ));
    let outcome = delete_target(&root_b, &fx.target, BuildsInRoot::AnyKeeps, |_| Ok(None));
    assert_eq!(outcome, DeleteOutcome::Kept(KeepReason::InUse));
    assert!(fx.target.join("debug").join("unit").exists());

    drop(build);
    assert!(matches!(
        try_lock_target_for_gc(&root_b, &fx.target).unwrap(),
        TargetGcLockOutcome::Acquired(_)
    ));
}

/// Mixed versions: an older soldr takes only its root's lease file.
#[test]
fn a_per_root_lease_alone_is_still_honoured() {
    let fx = Fixture::new();
    let (root_a, _) = fx.roots();
    let lock_path = crate::cache_lib::target_lease::target_lease_lock_path(&root_a, &fx.target);
    fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
    let old_build = try_lock_shared_owned(File::create(&lock_path).unwrap()).unwrap();

    let outcome = delete_target(&root_a, &fx.target, BuildsInRoot::AnyKeeps, |_| Ok(None));

    assert_eq!(
        outcome,
        DeleteOutcome::Kept(KeepReason::Recheck("target_lease_held".into()))
    );
    assert!(fx.target.exists());
    drop(old_build);
}

/// The caller judged the artifact idle; a user arrives before the lock.
#[test]
fn a_user_arriving_before_the_lock_keeps_the_files() {
    let fx = Fixture::new();
    let user = Cell::new(None);
    let arrive = || user.set(Some(fx.books.acquire_use(&fx.target).unwrap()));
    let hooks = DeleteHooks {
        before_lock: Some(&arrive),
        after_release: None,
        ..DeleteHooks::default()
    };

    let outcome = fx
        .books
        .delete_artifact_hooked(&fx.target, &hooks, |_| Ok(Recheck::Delete(())));

    assert_eq!(outcome, DeleteOutcome::Kept(KeepReason::InUse));
    assert!(fx.target.join("debug").join("unit").exists());
}

/// A user that arrives between the check and the rename waits, so what it
/// writes is never part of the deleted tree.
#[test]
fn a_user_arriving_during_the_recheck_cannot_slip_in() {
    let fx = Fixture::new();
    let (books, target) = (fx.books.clone(), fx.target.clone());
    let mut user = None;

    let outcome = fx.books.delete_artifact(&fx.target, |_| {
        let lock = File::open(books.lock_path(&target)?)?;
        assert!(
            try_lock_shared_owned(lock).is_err(),
            "a shared lease must not be available during the re-check"
        );
        user = Some(std::thread::spawn(move || {
            let lease = books.acquire_use(&target).unwrap();
            fs::create_dir_all(&target).unwrap();
            fs::write(target.join("new"), "new").unwrap();
            drop(lease);
        }));
        Ok(Recheck::Delete(()))
    });

    user.unwrap().join().unwrap();
    assert_eq!(outcome, DeleteOutcome::Deleted);
    assert!(fx.target.join("new").exists());
}

#[test]
fn a_user_arriving_after_release_keeps_its_new_files() {
    let fx = Fixture::new();
    let arrive = |staging: &Path| {
        assert!(staging.join("debug").join("unit").exists());
        let lease = fx.books.acquire_use(&fx.target).unwrap();
        fs::create_dir_all(&fx.target).unwrap();
        fs::write(fx.target.join("new"), "new").unwrap();
        drop(lease);
        // The deleter still leases the tree it is removing.
        assert_eq!(fx.books.reap_leftovers(staging.parent().unwrap()), 0);
    };
    let hooks = DeleteHooks {
        after_release: Some(&arrive),
        ..DeleteHooks::default()
    };

    let outcome = fx
        .books
        .delete_artifact_hooked(&fx.target, &hooks, |_| Ok(Recheck::Delete(())));

    assert_eq!(outcome, DeleteOutcome::Deleted);
    assert!(fx.target.join("new").exists());
}

#[test]
fn a_recheck_that_refuses_or_fails_keeps_the_artifact() {
    let fx = Fixture::new();
    let refused = fx
        .books
        .delete_artifact::<()>(&fx.target, |_| Ok(Recheck::Keep("pinned".into())));
    assert_eq!(
        refused,
        DeleteOutcome::Kept(KeepReason::Recheck("pinned".into()))
    );
    let failed = fx
        .books
        .delete_artifact::<()>(&fx.target, |_| Err(io::Error::other("registry")));
    assert!(matches!(
        failed,
        DeleteOutcome::Kept(KeepReason::Unknown(_))
    ));
    assert!(fx.target.join("debug").join("unit").exists());
}

#[test]
fn a_dead_deleters_leftover_is_reaped_by_the_next_deletion() {
    let fx = Fixture::new();
    let parent = fx.target.parent().unwrap();
    let leftover = parent.join(format!("{STAGING_PREFIX}1-0-0"));
    fs::create_dir_all(leftover.join("debug")).unwrap();

    assert_eq!(fx.delete(), DeleteOutcome::Deleted);

    assert!(!leftover.exists());
}

#[test]
fn the_lease_directory_is_never_deleted() {
    let fx = Fixture::new();
    drop(fx.books.acquire_use(&fx.target).unwrap());
    let base = fx.books.path().parent().unwrap();
    for path in [fx.temp.path(), base, fx.books.path()] {
        let outcome = fx.books.delete_artifact(path, |_| Ok(Recheck::Delete(())));
        assert!(
            matches!(outcome, DeleteOutcome::Kept(KeepReason::Unsafe(_))),
            "{}: {outcome:?}",
            path.display()
        );
    }
}

#[test]
fn an_unusable_lease_directory_deletes_nothing() {
    let fx = Fixture::new();
    let (root_a, _) = fx.roots();
    let base = fx.temp.path().join("books");
    fs::remove_dir_all(&base).unwrap();
    fs::write(&base, "a file where the directory belongs").unwrap();

    assert!(matches!(
        fx.delete(),
        DeleteOutcome::Kept(KeepReason::Unknown(_))
    ));
    assert!(matches!(
        try_lock_target_for_gc(&root_a, &fx.target).unwrap(),
        TargetGcLockOutcome::Busy(TargetBusyReason::HostLeaseUnreadable(_))
    ));
    assert!(fx.target.join("debug").join("unit").exists());
    // A build goes on without the host-wide lease.
    let build = TargetBuildLease::acquire(&root_a, &fx.target).unwrap();
    assert!(build.host_lock_path().is_none());
}

#[test]
fn a_lease_directory_without_permissions_deletes_nothing() {
    let fx = Fixture::new();
    drop(fx.books.acquire_use(&fx.target).unwrap());
    crate::platform::fs::permissions::restore_mode(fx.books.path(), Some(0o000)).unwrap();
    // Windows has no modes and root ignores them; neither can show this.
    let unreadable = fs::read_dir(fx.books.path()).is_err();

    let outcome = unreadable.then(|| fx.delete());

    crate::platform::fs::permissions::restore_mode(fx.books.path(), Some(0o700)).unwrap();
    if let Some(outcome) = outcome {
        assert!(matches!(
            outcome,
            DeleteOutcome::Kept(KeepReason::Unknown(_))
        ));
        assert!(fx.target.join("debug").join("unit").exists());
    }
}

/// Run the ignored helper in `directory` and wait until it says it is ready.
/// The second value is false if it exited without doing so.
fn spawn_helper(books: &LeaseDirectory, directory: &Path) -> (std::process::Child, bool) {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "cache_lib::artifact_lease::tests::subprocess_hold_artifact_lease",
            "--nocapture",
        ])
        .env_key(
            EnvKey::SoldrArtifactLeaseDir,
            books.path().parent().unwrap(),
        )
        .current_dir(directory)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let ready = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map_while(Result::ok)
        .any(|line| line.contains(HOLDER_READY));
    (child, ready)
}

/// `kill` is SIGKILL on Unix and TerminateProcess on Windows.
fn kill(mut child: std::process::Child) {
    child.kill().unwrap();
    child.wait().unwrap();
}

#[test]
fn sigkill_of_a_holder_frees_the_artifact_at_once() {
    let fx = Fixture::new();
    // The helper leases its working directory.
    fs::write(fx.target.join(HOLDER_MARKER), "").unwrap();
    let (child, ready) = spawn_helper(&fx.books, &fx.target);
    let while_alive = fx.delete();

    kill(child);

    assert!(ready, "the helper never took its lease");
    assert_eq!(while_alive, DeleteOutcome::Kept(KeepReason::InUse));
    assert_eq!(fx.delete(), DeleteOutcome::Deleted);
}

#[test]
fn a_killed_deleters_tree_is_reaped_without_another_deletion() {
    let fx = Fixture::new();
    // The helper deletes the `target` in its working directory.
    let parent = fx.target.parent().unwrap();
    fs::write(parent.join(DELETER_MARKER), "").unwrap();
    let (child, ready) = spawn_helper(&fx.books, parent);
    let (alive_reaped, alive_left) = (fx.books.reap_pending(), fx.leftovers());

    kill(child);

    assert!(ready, "the helper never reached its removal");
    assert_eq!((alive_reaped, alive_left), (0, 1), "a live deleter's tree");
    assert_eq!(fx.books.reap_pending(), 1);
    assert_eq!(fx.leftovers(), 0);
    assert_eq!(fx.books.reap_pending(), 0, "the record is gone too");
}

/// Say so, then wait to be killed.
fn ready_and_park() -> ! {
    println!("\n{HOLDER_READY}");
    loop {
        std::thread::park();
    }
}

#[test]
#[ignore = "helper process for the SIGKILL tests"]
fn subprocess_hold_artifact_lease() {
    let here = std::env::current_dir().unwrap();
    if here.join(HOLDER_MARKER).is_file() {
        let _lease = acquire_use(&here).unwrap();
        ready_and_park();
    } else if here.join(DELETER_MARKER).is_file() {
        let stop = |_: &Path| ready_and_park();
        let hooks = DeleteHooks {
            after_release: Some(&stop),
            ..DeleteHooks::default()
        };
        let books = LeaseDirectory::host().unwrap();
        books.delete_artifact_hooked(&here.join("target"), &hooks, |_| Ok(Recheck::Delete(())));
    }
}

#[test]
fn delete_target_keeps_a_target_that_only_cargo_holds() {
    let fx = Fixture::new();
    let (root_a, _) = fx.roots();
    let cargo_lock = fx.target.join("debug").join(".cargo-lock");
    let held = try_lock_exclusive_owned(File::create(&cargo_lock).unwrap()).unwrap();

    let outcome = delete_target(&root_a, &fx.target, BuildsInRoot::AnyKeeps, |_| Ok(None));

    assert!(
        matches!(&outcome, DeleteOutcome::Kept(KeepReason::Recheck(why)) if why.starts_with("cargo_lock_held")),
        "{outcome:?}"
    );
    drop(held);
    assert_eq!(
        delete_target(&root_a, &fx.target, BuildsInRoot::AnyKeeps, |_| Ok(Some(
            "pinned".into()
        ))),
        DeleteOutcome::Kept(KeepReason::Recheck("pinned".into()))
    );
    assert_eq!(
        delete_target(&root_a, &fx.target, BuildsInRoot::AnyKeeps, |_| Ok(None)),
        DeleteOutcome::Deleted
    );
}

#[test]
fn a_user_learns_that_the_artifact_was_renamed_away_while_it_waited() {
    let fx = Fixture::new();
    let (books, target) = (fx.books.clone(), fx.target.clone());
    let mut user = None;

    let outcome = fx.books.delete_artifact(&fx.target, |_| {
        let (waiting, is_waiting) = std::sync::mpsc::channel();
        user = Some(std::thread::spawn(move || {
            books
                .acquire_use_announcing(&target, move || waiting.send(()))
                .unwrap()
                .state()
        }));
        is_waiting.recv().map_err(io::Error::other)?;
        Ok(Recheck::Delete(()))
    });

    assert_eq!(outcome, DeleteOutcome::Deleted);
    assert_eq!(user.unwrap().join().unwrap(), ArtifactState::RenamedAway);
    let state = |path: &Path| fx.books.acquire_use(path).unwrap().state();
    assert_eq!(state(&fx.target), ArtifactState::Absent);
    fs::create_dir_all(&fx.target).unwrap();
    assert_eq!(state(&fx.target), ArtifactState::Present);
}

#[test]
fn a_user_that_cannot_register_is_told() {
    let fx = Fixture::new();
    let base = fx.temp.path().join("books");
    fs::remove_dir_all(&base).unwrap();
    fs::write(&base, "not a directory").unwrap();

    let unprotected = fx.books.acquire_use(&fx.target).unwrap_err();

    assert!(unprotected.to_string().contains("could not lease"));
    assert!(acquire_use(&fx.target).is_err());
}

#[test]
fn a_lock_file_that_can_only_be_read_still_locks() {
    let fx = Fixture::new();
    drop(fx.books.acquire_use(&fx.target).unwrap());
    let lock = fx.books.lock_path(&fx.target).unwrap();
    // As a file another user created looks: readable, not writable.
    crate::platform::fs::permissions::restore_mode(&lock, Some(0o444)).unwrap();

    let user = fx.books.acquire_use(&fx.target).unwrap();
    assert!(fx.books.try_exclusive(&fx.target).unwrap().is_none());
    drop(user);
    assert!(fx.books.try_exclusive(&fx.target).unwrap().is_some());
    crate::platform::fs::permissions::restore_mode(&lock, Some(0o644)).unwrap();
}

#[test]
fn the_renamed_tree_is_invisible_to_git() {
    let fx = Fixture::new();
    fs::write(fx.target.join(".gitignore"), "!debug\n").unwrap();
    let seen = Cell::new(false);
    let inspect = |staging: &Path| {
        let rules = fs::read_to_string(staging.join(".gitignore")).unwrap();
        assert_eq!(rules.lines().last(), Some("*"), "{rules:?}");
        seen.set(true);
    };
    let hooks = DeleteHooks {
        after_release: Some(&inspect),
        ..DeleteHooks::default()
    };

    let outcome = fx
        .books
        .delete_artifact_hooked(&fx.target, &hooks, |_| Ok(Recheck::Delete(())));

    assert_eq!(outcome, DeleteOutcome::Deleted);
    assert!(seen.get());
}

#[test]
fn a_failed_rename_leaves_the_artifact_as_it_was() {
    let fx = Fixture::new();
    let parent = fx.target.parent().unwrap();
    crate::platform::fs::permissions::restore_mode(parent, Some(0o555)).unwrap();
    // Windows has no modes and root ignores them.
    let read_only = fs::create_dir_all(parent.join("probe")).is_err();

    let outcome = read_only.then(|| fx.delete());

    crate::platform::fs::permissions::restore_mode(parent, Some(0o755)).unwrap();
    if let Some(outcome) = outcome {
        assert!(matches!(
            outcome,
            DeleteOutcome::Kept(KeepReason::Unknown(_))
        ));
        assert!(!fx.target.join(".gitignore").exists());
        assert_eq!(fx.books.reap_pending(), 0);
    }
}

#[test]
fn the_documented_lock_file_name_is_pinned() {
    // docs/ARTIFACT_LEASES.md, "Worked example". Scripts compute this too.
    let path = Path::new("/home/alice/project/target");
    assert_eq!(lock_file_name_for(path, false), "cc53.lock");
    let cased = Path::new("/Users/Alice/Project/Target");
    let folded = Path::new("/users/alice/project/target");
    assert_eq!(
        lock_file_name_for(cased, true),
        lock_file_name_for(folded, false)
    );
    assert_eq!(
        lock_file_name_for(Path::new(r"\\?\C:\proj\target"), true),
        lock_file_name_for(Path::new(r"c:\proj\target"), false)
    );
}

#[test]
fn a_path_keeps_one_name_before_and_after_it_exists() {
    let fx = Fixture::new();
    let later = fx.temp.path().join("checkout").join("later").join("target");
    let before = fx.books.lock_path(&later).unwrap();
    fs::create_dir_all(&later).unwrap();
    assert_eq!(fx.books.lock_path(&later).unwrap(), before);
    assert_eq!(
        fx.books
            .lock_path(&later.join(".").join("..").join("target"))
            .unwrap(),
        before
    );
}

#[test]
fn a_symlinked_spelling_shares_the_lease_and_the_link_is_not_deleted() {
    let fx = Fixture::new();
    let link = fx.temp.path().join("link");
    let source = fx.temp.path().join("checkout");
    if crate::platform::fs::links::create(&source.to_string_lossy(), &link, true).is_err() {
        // Windows without the symlink privilege.
        return;
    }
    assert_eq!(
        fx.books.lock_path(&link.join("target")).unwrap(),
        fx.books.lock_path(&fx.target).unwrap()
    );
    let outcome = fx.books.delete_artifact(&link, |_| Ok(Recheck::Delete(())));
    assert!(matches!(
        outcome,
        DeleteOutcome::Kept(KeepReason::Unsafe(_))
    ));
    // A dangling link is keyed by what it will name.
    let dangling = fx.temp.path().join("dangling");
    let missing = fx.temp.path().join("not-yet");
    crate::platform::fs::links::create(&missing.to_string_lossy(), &dangling, true).unwrap();
    assert_eq!(
        fx.books.lock_path(&dangling).unwrap(),
        fx.books.lock_path(&missing).unwrap()
    );
}

#[test]
fn a_relative_lease_directory_is_refused() {
    assert!(LeaseDirectory::at("relative/books").is_err());
}

#[test]
fn delete_target_keeps_a_target_while_any_build_lease_is_held_in_the_root() {
    let fx = Fixture::new();
    let (root_a, _) = fx.roots();
    // All an older soldr holds: no target lease, only `build-leases/`.
    let build = BuildActivityLease::acquire(&root_a, 7).unwrap();

    let outcome = delete_target(&root_a, &fx.target, BuildsInRoot::AnyKeeps, |_| Ok(None));

    assert!(
        matches!(&outcome, DeleteOutcome::Kept(KeepReason::Recheck(why)) if why.starts_with("build_lease_active")),
        "{outcome:?}"
    );
    drop(build);
    assert_eq!(
        delete_target(&root_a, &fx.target, BuildsInRoot::AnyKeeps, |_| Ok(None)),
        DeleteOutcome::Deleted
    );
}

#[test]
fn a_deleter_never_creates_the_lease_directory() {
    let fx = Fixture::new();
    let (root_a, _) = fx.roots();
    let base = fx.temp.path().join("books");
    // Wiped, say by a temporary-file cleaner: every held lease is lost.
    fs::remove_dir_all(&base).unwrap();

    for outcome in [
        fx.delete(),
        delete_target(&root_a, &fx.target, BuildsInRoot::AnyKeeps, |_| Ok(None)),
    ] {
        assert!(
            matches!(outcome, DeleteOutcome::Kept(KeepReason::Unknown(_))),
            "{outcome:?}"
        );
    }
    assert!(matches!(
        try_lock_target_for_gc(&root_a, &fx.target).unwrap(),
        TargetGcLockOutcome::Busy(TargetBusyReason::HostLeaseUnreadable(_))
    ));
    assert_eq!(fx.books.reap_pending(), 0);
    assert!(!base.exists(), "a deleter created the lease directory");

    // A user creates it, and deleters work again.
    drop(fx.books.acquire_use(&fx.target).unwrap());
    assert_eq!(fx.delete(), DeleteOutcome::Deleted);
}

#[test]
fn a_build_leases_the_soldr_root_it_uses() {
    let fx = Fixture::new();
    let (root_a, _) = fx.roots();

    let build = BuildActivityLease::acquire(&root_a, 7).unwrap();

    assert!(fx.books.try_exclusive(&root_a.root).unwrap().is_none());
    drop(build);
    assert!(fx.books.try_exclusive(&root_a.root).unwrap().is_some());
}

#[test]
fn delete_target_can_let_go_of_cargos_lock_files_before_the_rename() {
    let fx = Fixture::new();
    let (root_a, _) = fx.roots();
    let cargo_lock = fx.target.join("debug").join(".cargo-lock");
    File::create(&cargo_lock).unwrap();
    for (close, free) in [(false, false), (true, true)] {
        let seen = Cell::new(None);
        let probe = || {
            let file = File::open(&cargo_lock).unwrap();
            seen.set(Some(try_lock_exclusive_owned(file).is_ok()));
        };

        let outcome = delete_target_closing(
            &root_a,
            &fx.target,
            BuildsInRoot::AnyKeeps,
            close,
            probe,
            |_| Ok(None),
        );

        assert_eq!(outcome, DeleteOutcome::Deleted);
        assert_eq!(seen.get(), Some(free), "close={close}");
        fs::create_dir_all(cargo_lock.parent().unwrap()).unwrap();
        File::create(&cargo_lock).unwrap();
    }
}

/// On Windows this is the test that the rename is not blocked by our handles.
#[test]
fn delete_target_removes_an_idle_target_that_has_a_cargo_lock() {
    let fx = Fixture::new();
    let (root_a, _) = fx.roots();
    File::create(fx.target.join("debug").join(".cargo-lock")).unwrap();

    let outcome = delete_target(&root_a, &fx.target, BuildsInRoot::AnyKeeps, |_| Ok(None));

    assert_eq!(outcome, DeleteOutcome::Deleted);
}

#[test]
fn a_held_maintenance_lease_is_used_instead_of_taken_again() {
    let fx = Fixture::new();
    let (root_a, root_b) = fx.roots();
    fn outcome(fx: &Fixture, root: &SoldrPaths, builds: BuildsInRoot<'_>) -> DeleteOutcome {
        delete_target(root, &fx.target, builds, |_| Ok(None))
    }
    let held = MaintenanceLease::try_acquire(&root_a).unwrap().unwrap();

    // Taking it a second time would keep the target for ever.
    assert!(matches!(
        outcome(&fx, &root_a, BuildsInRoot::AnyKeeps),
        DeleteOutcome::Kept(KeepReason::Recheck(_))
    ));
    // Another root's lease proves nothing about this one.
    let other = MaintenanceLease::try_acquire(&root_b).unwrap().unwrap();
    assert!(matches!(
        outcome(&fx, &root_a, BuildsInRoot::Held(&other)),
        DeleteOutcome::Kept(KeepReason::Recheck(_))
    ));
    assert_eq!(
        outcome(&fx, &root_a, BuildsInRoot::Held(&held)),
        DeleteOutcome::Deleted
    );

    fs::create_dir_all(&fx.target).unwrap();
    assert_eq!(
        outcome(&fx, &root_a, BuildsInRoot::Owned(held)),
        DeleteOutcome::Deleted
    );
    assert!(MaintenanceLease::try_acquire(&root_a).unwrap().is_some());
}

/// Stale and pressure GC: what keeps an idle target, per build lease held.
#[test]
fn only_an_undeclared_build_lease_keeps_an_idle_target_from_stale_gc() {
    let fx = Fixture::new();
    let (root_a, _) = fx.roots();
    let delete = || {
        delete_target(&root_a, &fx.target, BuildsInRoot::UndeclaredKeeps, |_| {
            Ok(None)
        })
    };
    let kept = |outcome: DeleteOutcome| match outcome {
        DeleteOutcome::Kept(KeepReason::Recheck(why)) => {
            assert!(why.starts_with(UNDECLARED_BUILD_REASON), "{why}");
        }
        other => panic!("not kept: {other:?}"),
    };
    let declared = |id| BuildActivityLease::acquire_declaring(&root_a, id, TargetLeases::Taken);
    let new = declared(1).unwrap();

    // An older soldr, alone and beside a new build.
    let old = BuildActivityLease::acquire(&root_a, 2).unwrap();
    kept(delete());
    drop(old);
    // A field that cannot be read, or says something else, counts as old.
    let other = declared(3).unwrap();
    let field = root_a.root.join("build-leases/declared/0000000000000003");
    fs::write(&field, "target_leases=maybe\n").unwrap();
    kept(delete());
    fs::remove_file(&field).unwrap();
    fs::create_dir(&field).unwrap();
    kept(delete());
    fs::remove_dir(&field).unwrap();
    drop(other);

    // Only new leases: the idle target goes, the leased one stays.
    let leased = fx.temp.path().join("checkout-2").join("target");
    fs::create_dir_all(&leased).unwrap();
    let build = TargetBuildLease::acquire(&root_a, &leased).unwrap();
    assert_eq!(delete(), DeleteOutcome::Deleted);
    let second = delete_target(&root_a, &leased, BuildsInRoot::UndeclaredKeeps, |_| {
        Ok(None)
    });
    assert!(matches!(second, DeleteOutcome::Kept(_)), "{second:?}");
    assert!(leased.exists());
    drop((build, new));
}

#[test]
fn a_root_is_not_deleted_while_a_lease_below_it_is_held() {
    let fx = Fixture::new();
    let (root_a, _) = fx.roots();
    let locked = || lock_root_for_deletion(&root_a).map(drop);

    // The host-wide lease a build takes on the root it uses.
    let used = fx.books.acquire_use(&root_a.root).unwrap();
    assert_eq!(locked(), Err("root_leased"));
    drop(used);
    // A target lease of this root, even with the host lease out of sight.
    let build = TargetBuildLease::acquire(&root_a, &fx.target).unwrap();
    assert_eq!(locked(), Err("target_lease_held"));
    drop(build);
    assert_eq!(locked(), Ok(()));

    fs::remove_dir_all(fx.temp.path().join("books")).unwrap();
    assert_eq!(locked(), Err("host_lease_unreadable"));
}
