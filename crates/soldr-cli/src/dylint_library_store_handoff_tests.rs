use super::*;

fn library(dir: &Path, name: &str, content: &str) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join(name);
    let bytes = soldr_core::test_util::synthetic_elf_cdylib(true, content.as_bytes());
    std::fs::write(&path, bytes).unwrap();
    path
}

fn lease(store: &Path, libraries: usize) -> LibraryStoreKeyLease {
    LibraryStoreKeyLease {
        mode: super::super::KeyLeaseMode::Publisher {
            lock: gc::lock_key(store).unwrap(),
            pending_stamps: Vec::new(),
        },
        libraries,
        store: store.to_path_buf(),
    }
}

/// Whether the lease on `store` ends within `bound`.
fn released(store: &Path, bound: Duration) -> bool {
    let deadline = std::time::Instant::now() + bound;
    while std::time::Instant::now() < deadline {
        if gc::try_lock_key(store).unwrap().is_some() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

fn signal_path(command: &Command) -> PathBuf {
    command
        .get_envs()
        .find(|(name, _)| *name == EnvKey::SoldrDylintLibraryHandoff.name())
        .and_then(|(_, value)| value)
        .map(PathBuf::from)
        .expect("the cargo-dylint child gets a signal path")
}

#[test]
fn the_lease_ends_when_every_library_was_copied_and_not_before() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let store = tmp.path().join("store");
    let mut command = Command::new("cargo");
    let handoff = LeaseHandoff::start(lease(&store, 2), &mut command);
    let signal = signal_path(&command);

    assert!(!released(&store, Duration::from_millis(200)));
    // One of two libraries: another toolchain's check is still to come.
    announce(&signal, 1).unwrap();
    assert!(!released(&store, Duration::from_millis(200)));
    announce(&signal, 2).unwrap();
    assert!(released(&store, Duration::from_secs(30)));
    drop(handoff);
}

#[test]
fn a_run_that_never_signals_holds_the_lease_to_its_end() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let store = tmp.path().join("store");
    let handoff = LeaseHandoff::start(lease(&store, 1), &mut Command::new("cargo"));
    assert!(!released(&store, Duration::from_millis(300)));
    drop(handoff);
    assert!(gc::try_lock_key(&store).unwrap().is_some());
}

#[test]
fn copies_survive_a_republished_store_and_are_reused_by_content() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root = tmp.path().join("published");
    let store = tmp.path().join("store");
    let one = library(&store, "libone@nightly.so", "first");

    let first = publish(&root, std::slice::from_ref(&one)).unwrap();
    let again = publish(&root, std::slice::from_ref(&one)).unwrap();
    assert_eq!(first.libraries, again.libraries);

    let first_bytes = soldr_core::test_util::synthetic_elf_cdylib(true, b"first");
    let second_bytes = soldr_core::test_util::synthetic_elf_cdylib(true, b"second");
    std::fs::write(&one, &second_bytes).unwrap();
    let second = publish(&root, &[one]).unwrap();
    assert_ne!(first.libraries, second.libraries);
    assert_eq!(std::fs::read(&first.libraries[0]).unwrap(), first_bytes);
    assert_eq!(std::fs::read(&second.libraries[0]).unwrap(), second_bytes);
}

/// soldr#5656 RED -> GREEN: a symbol-less stub dylib must be rejected by
/// `publish` rather than cached into `<root>/dylint/published/`.
#[test]
fn symbol_less_stub_dylib_is_refused_by_handoff_publish() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root = tmp.path().join("published");
    let stub = tmp.path().join("libsoldr_dylints@nightly.dylib");
    std::fs::write(
        &stub,
        soldr_core::test_util::synthetic_macho_cdylib(false, &vec![0u8; 16 * 1024]),
    )
    .unwrap();
    match publish(&root, &[stub]) {
        Ok(_) => panic!("stub dylib must be rejected"),
        Err(err) => assert!(err.to_string().contains("dylint_version"), "{err}"),
    }
}

#[test]
fn two_libraries_with_one_name_are_refused() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let a = library(&tmp.path().join("a"), "libone@nightly.so", "a");
    let b = library(&tmp.path().join("b"), "libone@nightly.so", "b");
    assert!(publish(&tmp.path().join("published"), &[a, b]).is_err());
}

#[test]
fn pruning_keeps_copies_a_check_still_loads() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root = tmp.path().join("published");
    let source = library(tmp.path(), "libone@nightly.so", "in use");
    let in_use = publish(&root, std::slice::from_ref(&source)).unwrap();
    std::fs::write(
        &source,
        soldr_core::test_util::synthetic_elf_cdylib(true, b"idle"),
    )
    .unwrap();
    let idle = publish(&root, std::slice::from_ref(&source))
        .unwrap()
        .libraries;
    for generation in 0..KEEP_PUBLISHED {
        // Entries are ordered by when they were last used.
        std::thread::sleep(Duration::from_millis(20));
        let tag = format!("newer {generation}");
        std::fs::write(
            &source,
            soldr_core::test_util::synthetic_elf_cdylib(true, tag.as_bytes()),
        )
        .unwrap();
        publish(&root, std::slice::from_ref(&source)).unwrap();
    }
    assert!(in_use.libraries[0].is_file());
    assert!(!idle[0].exists());
}

/// soldr#4488: a `--no-build` run loads straight from the store, so it waits
/// for a build of that entry, and the next build waits for it.
#[test]
fn store_readers_wait_for_a_build_and_a_build_waits_for_store_readers() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let store = tmp.path().join("store");
    let mut command = Command::new("cargo");
    let build = LeaseHandoff::start(lease(&store, 1), &mut command);
    let (send, acquired) = std::sync::mpsc::sync_channel(1);
    let reader = std::thread::spawn({
        let store = store.clone();
        move || send.send(gc::lock_key_shared(&store).unwrap()).unwrap()
    });
    assert!(acquired.recv_timeout(Duration::from_millis(300)).is_err());

    announce(&signal_path(&command), 1).unwrap();
    let reading = acquired.recv_timeout(Duration::from_secs(30)).unwrap();
    assert!(!released(&store, Duration::from_millis(200)));
    drop(reading);
    assert!(released(&store, Duration::from_secs(30)));
    reader.join().unwrap();
    drop(build);
}

#[test]
fn exclusive_handoff_advertises_parent_store_lock_until_released_and_shared_does_not() {
    let _env_guard = crate::TEST_PROCESS_ENV_LOCK.lock();
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let store = tmp.path().join("store");
    std::fs::create_dir_all(&store).unwrap();
    let canonical_store = store.canonicalize().unwrap();

    // Exclusive lease advertises ownership while held, then clears on handoff.
    let mut cmd_ex = Command::new("cargo");
    let handoff_ex = LeaseHandoff::start(lease(&store, 1), &mut cmd_ex);
    let sig_ex = signal_path(&cmd_ex);
    {
        let _sig_env = crate::EnvVarGuard::set(EnvKey::SoldrDylintLibraryHandoff, &sig_ex);
        assert!(
            parent_holds_exclusive_store_lock(&canonical_store),
            "active exclusive lease must advertise store ownership to nested builds"
        );
        announce(&sig_ex, 1).unwrap();
        assert!(released(&store, Duration::from_secs(30)));
        assert!(
            !parent_holds_exclusive_store_lock(&canonical_store),
            "released lease must clear exclusive-store ownership marker"
        );
    }
    drop(handoff_ex);

    // Shared (`--no-build`) lease must NEVER advertise exclusive ownership.
    let shared_lease = LibraryStoreKeyLease {
        mode: super::super::KeyLeaseMode::Reader {
            _lock: gc::lock_key_shared(&store).unwrap(),
        },
        libraries: 1,
        store: store.clone(),
    };
    let mut cmd_sh = Command::new("cargo");
    let handoff_sh = LeaseHandoff::start(shared_lease, &mut cmd_sh);
    let sig_sh = signal_path(&cmd_sh);
    {
        let _sig_env = crate::EnvVarGuard::set(EnvKey::SoldrDylintLibraryHandoff, &sig_sh);
        assert!(
            !parent_holds_exclusive_store_lock(&canonical_store),
            "shared reader lease must not advertise exclusive store ownership"
        );
    }
    drop(handoff_sh);
}
