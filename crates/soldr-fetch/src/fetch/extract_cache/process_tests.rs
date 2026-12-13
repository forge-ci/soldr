use super::*;
use soldr_core::core::CommandEnvExt as _;
use std::io::Read;
use std::process::{Command, Stdio};
use std::time::Duration;

const CHILD_ROOT: &str = "SOLDR_TEST_EXTRACT_CHILD_ROOT";
const CHILD_DEST: &str = "SOLDR_TEST_EXTRACT_CHILD_DEST";
const CHILD_TEST: &str = "fetch::extract_cache::process_tests::killed_extraction_recovers";
const CHILD_TIMEOUT: Duration = Duration::from_secs(30);

fn profile() -> Profile {
    Profile::new(&sha256_of(b"process fixture"), "fixture/1", "")
}

#[test]
fn killed_extraction_recovers() {
    if let Some(root) = soldr_core::core::EnvKey::SoldrTestExtractChildRoot.get_os() {
        let root = PathBuf::from(root);
        if let Some(dest) = soldr_core::core::EnvKey::SoldrTestExtractChildDest.get_os() {
            let runtime = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            runtime
                .block_on(materialize(
                    Some(&root),
                    profile(),
                    Path::new(&dest),
                    async |tree| {
                        fs::write(tree.join("payload"), b"complete")?;
                        Ok(())
                    },
                ))
                .unwrap();
            return;
        }
        populate(&root, profile(), |tree| {
            fs::write(tree.join("partial"), b"incomplete")?;
            // Signal only after writing into the private tree. Keep the
            // staging directory and both locks live until the parent kills us.
            fs::write(root.join("ready"), b"")?;
            let _ = io::stdin().read(&mut [0])?;
            Err(invalid("parent closed the handshake pipe").into())
        })
        .unwrap();
        return;
    }

    if os() == HostOs::Windows {
        return;
    }
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root = root.path();
    let mut child =
        crate::platform::wait::spawn_owned(extractor_command(root).stdin(Stdio::piped())).unwrap();
    let deadline = std::time::Instant::now() + CHILD_TIMEOUT;
    let ready = root.join("ready");
    while !ready.exists() && std::time::Instant::now() < deadline {
        if let Some(status) = child.try_wait().unwrap() {
            panic!("extractor exited before reaching staging: {status}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    child.kill().unwrap();
    assert!(child.wait().unwrap().code().is_none());
    assert!(ready.exists(), "extractor never reached staging");
    let entry = root.join("v1").join(profile().key());
    assert!(
        !entry.exists(),
        "killed extraction published its partial tree"
    );

    assert!(populate(root, profile(), |tree| {
        fs::write(tree.join("payload"), b"complete")?;
        Ok(())
    })
    .unwrap());
    assert_eq!(fs::read(entry.join("tree/payload")).unwrap(), b"complete");
    assert!(!entry.join("tree/partial").exists());
}

fn extractor_command(root: &Path) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", CHILD_TEST])
        .env_key(soldr_core::core::EnvKey::SoldrTestExtractChildRoot, root);
    command
}

#[test]
fn concurrent_extractor_processes_publish_once() {
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root = root.path();
    let destinations = [
        kernal_api::fs::TemporaryDirectory::new_in(root).unwrap(),
        kernal_api::fs::TemporaryDirectory::new_in(root).unwrap(),
        kernal_api::fs::TemporaryDirectory::new_in(root).unwrap(),
    ];
    std::thread::scope(|scope| {
        for dest in &destinations {
            scope.spawn(move || {
                let output = crate::platform::wait::output_for(
                    extractor_command(root).env_key(
                        soldr_core::core::EnvKey::SoldrTestExtractChildDest,
                        dest.path(),
                    ),
                    CHILD_TIMEOUT,
                )
                .unwrap();
                assert!(
                    output.status.success(),
                    "{}\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                assert_eq!(fs::read(dest.path().join("payload")).unwrap(), b"complete");
            });
        }
    });
    assert_eq!(fs::read_dir(root.join("v1")).unwrap().count(), 1);
    let stats: Stats =
        serde_json::from_reader(File::open(root.join("stats.json")).unwrap()).unwrap();
    assert_eq!((stats.extract_misses, stats.extract_hits), (1, 2));
}

#[test]
fn cross_device_cache_publication_falls_back() {
    if os() != HostOs::Linux {
        return;
    }
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let Ok(other_device) = kernal_api::fs::TemporaryDirectory::new_in("/dev/shm") else {
        return;
    };
    let probe = kernal_api::fs::TemporaryFile::new_in(other_device.path()).unwrap();
    let link = fs::hard_link(probe.path(), root.path().join("probe"));
    if !link.is_err_and(|error| error.kind() == io::ErrorKind::CrossesDevices) {
        return;
    }
    links::create(
        other_device.path().to_str().unwrap(),
        &root.path().join("tmp"),
        true,
    )
    .unwrap();
    let dest = kernal_api::fs::TemporaryDirectory::new_in(root.path()).unwrap();
    let runtime = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let mut decompressions = 0;
    runtime
        .block_on(materialize(
            Some(root.path()),
            profile(),
            dest.path(),
            async |tree| {
                decompressions += 1;
                fs::write(tree.join("payload"), b"complete")?;
                Ok(())
            },
        ))
        .unwrap();
    assert_eq!(decompressions, 1);
    assert_eq!(fs::read(dest.path().join("payload")).unwrap(), b"complete");
    assert_eq!(fs::read_dir(root.path().join("v1")).unwrap().count(), 0);

    // A valid cache entry still serves a scope on a different device,
    // where materialization cannot hardlink its payload.
    let cache = root.path().join("local-cache");
    assert!(populate(&cache, profile(), |tree| {
        fs::write(tree.join("payload"), b"complete")?;
        Ok(())
    })
    .unwrap());
    runtime
        .block_on(materialize(
            Some(&cache),
            profile(),
            other_device.path(),
            async |_| panic!("a cross-device cache hit must skip extraction"),
        ))
        .unwrap();
    assert_eq!(
        fs::read(other_device.path().join("payload")).unwrap(),
        b"complete"
    );
}

/// RED -> GREEN for soldr#4694 (#4686 TOCTOU twin in `copy_tree`):
/// concurrent `copy_tree` overlays into a shared destination containing
/// directories, files, and symlinks must not fail with `NotFound` or
/// `AlreadyExists`, and must never truncate hardlinked source files.
#[test]
fn copy_tree_is_idempotent_under_concurrent_symlink_and_file_overlays() {
    use std::sync::Arc;

    const ROUNDS: usize = 8;
    const THREADS: usize = 8;

    for round in 0..ROUNDS {
        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let tree = tmp.path().join("tree");
        let dest = tmp.path().join("dest");
        fs::create_dir_all(tree.join("bin")).unwrap();
        fs::create_dir_all(&dest).unwrap();
        fs::write(tree.join("bin/tool"), b"payload").unwrap();
        crate::platform::fs::links::create("tool", &tree.join("bin/alias"), false).unwrap();

        let barrier = Arc::new(crate::platform::wait::Barrier::new(THREADS));
        let mut handles = Vec::with_capacity(THREADS);
        for thread_idx in 0..THREADS {
            let tree = tree.clone();
            let dest = dest.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier
                    .wait_for(crate::platform::wait::HELPER_JOIN)
                    .expect("barrier wait");
                super::copy_tree(&tree, &dest, false).map_err(|error| (round, thread_idx, error))
            }));
        }
        for handle in handles {
            if let Err((round, thread_idx, error)) =
                crate::platform::wait::join_for(handle, crate::platform::wait::HELPER_JOIN)
                    .expect("copy_tree worker must join within budget")
            {
                panic!("concurrent copy_tree failed (round {round}, thread {thread_idx}): {error}");
            }
        }
        assert_eq!(fs::read(tree.join("bin/tool")).unwrap(), b"payload");
        assert_eq!(fs::read(dest.join("bin/tool")).unwrap(), b"payload");
        assert_eq!(
            fs::read_link(dest.join("bin/alias")).unwrap(),
            std::path::PathBuf::from("tool")
        );
    }
}
