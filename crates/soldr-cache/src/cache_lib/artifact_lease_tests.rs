use super::*;
use crate::cache_lib::target_lease::{
    recheck_target_for_deletion, try_lock_target_for_gc, TargetBuildLease, TargetBusyReason,
    TargetGcLockOutcome,
};
use crate::core::{CommandEnvExt as _, SoldrPaths};
use soldr_core::test_util::ScopedEnv;
use std::cell::Cell;
use std::io::{BufRead as _, BufReader};
use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Marker that turns the ignored helper test into a lease holder.
const HOLDER_MARKER: &str = "artifact-lease-holder";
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
    let outcome = fx.books.delete_artifact(&fx.target, |target| {
        recheck_target_for_deletion(&root_b, target)
    });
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

    let outcome = fx.books.delete_artifact(&fx.target, |target| {
        recheck_target_for_deletion(&root_a, target)
    });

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
        before_lock: None,
        after_release: Some(&arrive),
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

#[test]
fn sigkill_of_a_holder_frees_the_artifact_at_once() {
    let fx = Fixture::new();
    // The helper leases its working directory.
    fs::write(fx.target.join(HOLDER_MARKER), "").unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "cache_lib::artifact_lease::tests::subprocess_hold_artifact_lease",
            "--nocapture",
        ])
        .env_key(
            EnvKey::SoldrArtifactLeaseDir,
            fx.books.path().parent().unwrap(),
        )
        .current_dir(&fx.target)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let ready = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map_while(Result::ok)
        .any(|line| line.contains(HOLDER_READY));
    let while_alive = fx.delete();

    // `kill` is SIGKILL on Unix and TerminateProcess on Windows.
    child.kill().unwrap();
    child.wait().unwrap();

    assert!(ready, "the helper never took its lease");
    assert_eq!(while_alive, DeleteOutcome::Kept(KeepReason::InUse));
    assert_eq!(fx.delete(), DeleteOutcome::Deleted);
}

#[test]
#[ignore = "helper process for sigkill_of_a_holder_frees_the_artifact_at_once"]
fn subprocess_hold_artifact_lease() {
    let artifact = std::env::current_dir().unwrap();
    if !artifact.join(HOLDER_MARKER).is_file() {
        return;
    }
    let _lease = acquire_use(&artifact).unwrap();
    println!("\n{HOLDER_READY}");
    loop {
        std::thread::park();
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
