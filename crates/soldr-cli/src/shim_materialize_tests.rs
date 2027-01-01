use super::*;

fn fake_source(tmp: &kernal_api::fs::TemporaryDirectory, bytes: &[u8]) -> PathBuf {
    let source = tmp.path().join("soldr");
    std::fs::write(&source, bytes).unwrap();
    source
}

// A minimal 64-bit LE Mach-O whose load-command region names
// @loader_path -- i.e. a binary that only runs from its own directory.
fn position_dependent_source(tmp: &kernal_api::fs::TemporaryDirectory) -> PathBuf {
    let payload = b"\x0c\x00\x00\x00@loader_path/../soldr.dylibs/liblzma.dylib\x00";
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&0xfeed_facfu32.to_le_bytes()); // magic
    bytes.extend_from_slice(&0u32.to_le_bytes()); // cputype
    bytes.extend_from_slice(&0u32.to_le_bytes()); // cpusubtype
    bytes.extend_from_slice(&2u32.to_le_bytes()); // filetype
    bytes.extend_from_slice(&1u32.to_le_bytes()); // ncmds
    bytes.extend_from_slice(&(payload.len() as u32).to_le_bytes()); // sizeofcmds
    bytes.extend_from_slice(&0u32.to_le_bytes()); // flags
    bytes.extend_from_slice(&0u32.to_le_bytes()); // reserved
    bytes.extend_from_slice(payload);
    let source = tmp.path().join("soldr");
    std::fs::write(&source, bytes).unwrap();
    source
}

// A minimal 64-bit LE ELF whose DT_RUNPATH is `$ORIGIN/../soldr.libs` --
// what maturin's repair writes for a bundled liblzma (soldr#3403).
fn origin_runpath_elf_source(tmp: &kernal_api::fs::TemporaryDirectory) -> PathBuf {
    let rpath = b"$ORIGIN/../soldr.libs\0";
    let (dyn_offset, dyn_size) = (64u64 + 2 * 56, 3 * 16u64);
    let strtab_offset = dyn_offset + dyn_size;
    let total = strtab_offset + rpath.len() as u64;
    let base = 0x40_0000u64;
    let mut bytes = b"\x7fELF\x02\x01\x01".to_vec();
    bytes.resize(16, 0);
    for (value, width) in [(3u64, 2), (62, 2), (1, 4), (0, 8), (64, 8), (0, 8), (0, 4)] {
        bytes.extend_from_slice(&value.to_le_bytes()[..width]);
    }
    for (value, width) in [(64u64, 2), (56, 2), (2, 2), (0, 6)] {
        bytes.extend_from_slice(&value.to_le_bytes()[..width]);
    }
    for (kind, offset, size) in [(1u32, 0u64, total), (2, dyn_offset, dyn_size)] {
        bytes.extend_from_slice(&kind.to_le_bytes());
        bytes.extend_from_slice(&5u32.to_le_bytes());
        for field in [offset, base + offset, base + offset, size, size, 8] {
            bytes.extend_from_slice(&field.to_le_bytes());
        }
    }
    for (tag, value) in [(5u64, base + strtab_offset), (29, 0), (0, 0)] {
        bytes.extend_from_slice(&tag.to_le_bytes());
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    bytes.extend_from_slice(rpath);
    let source = tmp.path().join("soldr");
    std::fs::write(&source, bytes).unwrap();
    source
}

#[test]
fn a_position_dependent_source_is_refused_for_the_broker_image() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let elf = origin_runpath_elf_source(&tmp);
    let error = require_relocatable(&elf, "the stable broker image")
        .expect_err("an $ORIGIN rpath cannot be copied to the broker path");
    assert!(
        error.contains("$ORIGIN") && error.contains("broker image"),
        "{error}"
    );

    let plain = tmp.path().join("plain");
    std::fs::write(&plain, b"#!/bin/sh\n").unwrap();
    assert!(require_relocatable(&plain, "the stable broker image").is_ok());
}

/// soldr#3831: the verdict is remembered per image content, so a fresh
/// root does not reparse the whole binary.
#[test]
fn loader_path_verdict_is_memoized_by_content() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let elf = origin_runpath_elf_source(&tmp);
    // This test temporarily writes a false verdict to the content-keyed
    // global memo. Give its ELF distinct content so parallel trampoline
    // tests cannot observe that deliberately false value.
    let mut bytes = std::fs::read(&elf).unwrap();
    bytes.extend_from_slice(b"memo-verdict-test-fixture:");
    bytes.extend_from_slice(tmp.path().to_string_lossy().as_bytes());
    std::fs::write(&elf, &bytes).unwrap();
    let other_tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let other = origin_runpath_elf_source(&other_tmp);
    assert!(
        bytes != std::fs::read(&other).unwrap(),
        "memo fixture must not share a digest with other ELF fixtures"
    );
    let dir = crate::daemon::image_hash::machine_scoped_cache_dir(&std::env::temp_dir());
    let digest = crate::daemon::image_hash::cached_blake3_hex(&dir, &elf).unwrap();
    let entry = dir.join(format!("{digest}.loader-path"));
    let _ = std::fs::remove_file(&entry);

    assert!(has_loader_path_reference(&elf));
    assert_eq!(std::fs::read(&entry).unwrap(), b"1");

    // A recorded verdict is served without reparsing: flip it and the
    // answer follows the memo, proving the read was skipped.
    std::fs::write(&entry, b"0").unwrap();
    assert!(!has_loader_path_reference(&elf));
    let _ = std::fs::remove_file(&entry);
}

#[test]
fn elf_with_an_origin_runpath_gets_a_trampoline() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let source = origin_runpath_elf_source(&tmp);
    let target = tmp.path().join("shims").join("rustc");

    let result = materialize_executable(&source, &target).unwrap();
    assert_eq!(result.link_mode, LINK_MODE_TRAMPOLINE);
    assert!(std::fs::read_to_string(&target)
        .unwrap()
        .starts_with("#!/bin/sh"));
}

// #1908: the guard belongs to materialize_executable, so every writer
// inherits it. Before this, rustc_wrapper_shim_binary and friends
// hardlinked the Mach-O straight into the shim dir and dyld aborted it
// -- and one of them overwrote a correct trampoline written moments
// earlier by `soldr shims`, so the same path could look right and then
// break.
#[test]
fn position_dependent_source_gets_a_trampoline() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let source = position_dependent_source(&tmp);
    let target = tmp.path().join("shims").join("rustc");

    let result = materialize_executable(&source, &target).unwrap();
    assert!(result.created);
    assert_eq!(result.link_mode, LINK_MODE_TRAMPOLINE);

    let body = std::fs::read_to_string(&target).unwrap();
    assert!(
        body.starts_with("#!/bin/sh"),
        "expected a trampoline: {body}"
    );
    // soldr#1934: this assertion used to demand the opposite -- the tool
    // name inserted ahead of `"$@"` -- and that is precisely what broke
    // every wheel install in 0.8.26. The wrapper contract is positional on
    // argv[1], so nothing may come between the shim and its arguments.
    assert!(
        !body.contains(" rustc \"$@\""),
        "the tool name must not be pushed into argv[1]: {body}"
    );
    assert!(
        body.trim_end().ends_with(" \"$@\""),
        "arguments must be forwarded verbatim: {body}"
    );
    // The identity travels in the environment instead, as the shim's $0.
    assert!(
        body.contains(crate::multicall::SHIM_ARGV0_ENV),
        "trampoline must carry its argv[0] identity: {body}"
    );
    assert!(
        body.contains(&source.to_string_lossy().to_string()),
        "trampoline must exec the source in place: {body}"
    );
}

// Idempotency matters here specifically: comparing a small script to a
// Mach-O always differs, so a naive byte comparison would republish the
// shim on every cargo invocation and undo the #1831 memo fast path.
#[test]
fn trampoline_materialization_is_idempotent() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let source = position_dependent_source(&tmp);
    let target = tmp.path().join("shims").join("rustc");

    assert!(materialize_executable(&source, &target).unwrap().created);
    let second = materialize_executable(&source, &target).unwrap();
    assert!(
        !second.created,
        "an unchanged trampoline must not be rewritten"
    );
    assert_eq!(second.link_mode, LINK_MODE_TRAMPOLINE);
}

// The reverse direction of the same bug: a stale hardlinked Mach-O
// sitting where a trampoline belongs must be replaced, not kept.
#[test]
fn trampoline_replaces_a_stale_hardlinked_shim() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let source = position_dependent_source(&tmp);
    let target = tmp.path().join("shims").join("rustc");
    std::fs::create_dir_all(target.parent().unwrap()).unwrap();
    std::fs::write(&target, std::fs::read(&source).unwrap()).unwrap();

    let result = materialize_executable(&source, &target).unwrap();
    assert!(result.created, "stale Mach-O shim must be replaced");
    assert!(std::fs::read_to_string(&target)
        .unwrap()
        .starts_with("#!/bin/sh"));
}

// Ordinary binaries must keep the fast path untouched -- the startup
// latency work in #1831/#1834 depends on it.
#[test]
fn ordinary_source_still_takes_the_hardlink_path() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let source = fake_source(&tmp, b"an ordinary binary mentioning nothing special");
    let target = tmp.path().join("shims").join("cargo");
    let result = materialize_executable(&source, &target).unwrap();
    assert!(result.created);
    assert_ne!(result.link_mode, LINK_MODE_TRAMPOLINE);
}

#[test]
fn materialize_executable_creates_matching_target() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let source = fake_source(&tmp, b"fake-soldr-v1");
    let target = tmp.path().join("cargo");
    let result = materialize_executable(&source, &target).unwrap();
    assert!(result.created);
    assert!([LINK_MODE_HARDLINK, LINK_MODE_REFLINK, LINK_MODE_COPY].contains(&result.link_mode));
    assert_eq!(std::fs::read(&target).unwrap(), b"fake-soldr-v1");
}

#[test]
fn materialize_executable_is_idempotent_for_matching_bytes() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let source = fake_source(&tmp, b"fake-soldr-v1");
    let target = tmp.path().join("rustc");
    assert!(materialize_executable(&source, &target).unwrap().created);
    let second = materialize_executable(&source, &target).unwrap();
    assert!(!second.created);
}

/// A `uv tool install` puts `~/.local/bin/soldr` on PATH as a symlink,
/// and on macOS `current_exe()` returns that unresolved path. Linking the
/// symlink itself made `soldr-daemon` a symlink to `.../bin/soldr`; the
/// broker canonicalizes it, stages the image as `soldr`, and the daemon
/// starts as the plain CLI (argv[0] `soldr`) and exits with usage.
fn symlinked_source(tmp: &kernal_api::fs::TemporaryDirectory) -> Option<PathBuf> {
    let real = fake_source(tmp, b"fake-soldr-v1");
    let link_dir = tmp.path().join("bin");
    std::fs::create_dir_all(&link_dir).unwrap();
    let link = link_dir.join("soldr");
    // Windows needs a privilege to create symlinks; the bug is Unix-only.
    crate::platform::fs::links::create(&real.to_string_lossy(), &link, false).ok()?;
    Some(link)
}

#[test]
fn symlinked_source_materializes_a_real_executable_not_a_symlink() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let Some(source) = symlinked_source(&tmp) else {
        return;
    };
    let target = source.with_file_name("soldr-daemon");
    materialize_executable(&source, &target).unwrap();
    assert!(!is_symlink(&target), "{} is a symlink", target.display());
    assert_eq!(
        std::fs::canonicalize(&target).unwrap().file_name(),
        Some(std::ffi::OsStr::new("soldr-daemon")),
        "the alias must keep its own name after canonicalization"
    );
    assert_eq!(std::fs::read(&target).unwrap(), b"fake-soldr-v1");
}

#[test]
fn a_symlinked_alias_left_by_an_older_soldr_is_replaced() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let Some(source) = symlinked_source(&tmp) else {
        return;
    };
    let target = source.with_file_name("soldr-daemon");
    // What older releases left behind: a link to the `soldr` symlink.
    crate::platform::fs::links::create(
        &std::fs::canonicalize(&source).unwrap().to_string_lossy(),
        &target,
        false,
    )
    .unwrap();
    let result = materialize_executable(&source, &target).unwrap();
    assert!(result.created);
    assert!(!is_symlink(&target), "{} is a symlink", target.display());
    // And it stays repaired: the next call is a no-op.
    assert!(!materialize_executable(&source, &target).unwrap().created);
}

#[test]
fn unchanged_copy_uses_validated_materialization_memo() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let source = fake_source(&tmp, b"fake-soldr-v1");
    let target = tmp.path().join("rustc");
    materialize_executable(&source, &target).unwrap();
    // Force the cross-volume fallback shape: the normal tempdir path
    // creates a hardlink, whose contents naturally change with source.
    std::fs::remove_file(&target).unwrap();
    std::fs::copy(&source, &target).unwrap();
    let copied = materialization_memo(&source, &target).unwrap();
    assert!(write_materialization_memo_if_unchanged(
        &source,
        &target,
        &copied.source,
        Some(&copied.target),
    ));

    assert!(materialization_memo_matches(&source, &target));
    let second = materialize_executable(&source, &target).unwrap();
    assert!(!second.created);

    let original_modified = std::fs::metadata(&source).unwrap().modified().unwrap();
    std::fs::remove_file(&source).unwrap();
    // A different length makes the FileStamp invalidation deterministic
    // even when two writes share one coarse filesystem timestamp.
    std::fs::write(&source, b"fake-soldr-v2-longer").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&source)
        .unwrap()
        .set_modified(original_modified)
        .unwrap();
    assert!(!materialization_memo_matches(&source, &target));
    let replaced = materialize_executable(&source, &target).unwrap();
    assert!(replaced.created);
    assert_eq!(std::fs::read(target).unwrap(), b"fake-soldr-v2-longer");
}

#[test]
fn memo_rejects_source_change_after_content_verification() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let source = fake_source(&tmp, b"fake-soldr-v1");
    let target = tmp.path().join("rustc");
    std::fs::copy(&source, &target).unwrap();
    let verified = materialization_memo(&source, &target).unwrap();
    assert!(executable_matches(&target, &source).unwrap());

    std::fs::remove_file(&source).unwrap();
    // Make the replacement a different length so the test proves a real
    // FileStamp change even on mounts whose timestamp granularity cannot
    // distinguish two immediate writes. Same-size content replacement is
    // covered by `unchanged_copy_uses_validated_materialization_memo`,
    // which restores the original mtime before the content comparison.
    std::fs::write(&source, b"fake-soldr-v2-longer").unwrap();
    assert!(!write_materialization_memo_if_unchanged(
        &source,
        &target,
        &verified.source,
        Some(&verified.target),
    ));
    assert!(!materialization_memo_path(&target).exists());
}

#[test]
fn materialize_executable_accepts_an_identical_concurrent_winner() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let source = fake_source(&tmp, b"fake-soldr-v1");
    let target = tmp.path().join("rustc");
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(16));
    let writers = (0..16)
        .map(|_| {
            let source = source.clone();
            let target = target.clone();
            let barrier = std::sync::Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                materialize_executable(&source, &target)
            })
        })
        .collect::<Vec<_>>();

    for writer in writers {
        writer
            .join()
            .expect("materialization writer panicked")
            .expect("concurrent materialization failed");
    }
    assert_eq!(std::fs::read(target).unwrap(), b"fake-soldr-v1");
}

#[test]
fn materialize_executable_replaces_different_bytes() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let source = fake_source(&tmp, b"fake-soldr-v1");
    let target = tmp.path().join("rustfmt");
    materialize_executable(&source, &target).unwrap();
    std::fs::remove_file(&source).unwrap();
    std::fs::write(&source, b"fake-soldr-v2").unwrap();
    let replaced = materialize_executable(&source, &target).unwrap();
    assert!(replaced.created);
    assert_eq!(std::fs::read(&target).unwrap(), b"fake-soldr-v2");
}

// Regression guard for the concurrent-install failure: reinstalling soldr
// while a build was running could not replace a shim whose image was
// mapped by a live `rustc` wrapper. Windows refuses to delete or overwrite
// a running executable, so the old publish path (`remove_file` + retry)
// burned all 20 attempts and returned an error, while a cargo process that
// spawned `<shims>/rustc` in the meantime saw a bare "cannot find the path
// specified" with no compiler diagnostics. Renaming the running image
// aside succeeds where deleting it cannot.
//
// This test fails against the pre-fix implementation.
#[test]
fn replaces_a_shim_whose_image_is_currently_running() {
    if crate::platform::host::facts::os() != crate::platform::host::facts::HostOs::Windows {
        // Only Windows refuses to delete or overwrite a running
        // image; the test fixtures are Windows-only.
        return;
    }
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let target = tmp.path().join("running-shim.exe");
    // A real executable is required: the point is a mapped image, which no
    // amount of fake bytes reproduces.
    let system_exe = std::path::Path::new(r"C:\Windows\System32\ping.exe");
    std::fs::copy(system_exe, &target).unwrap();

    let mut child = std::process::Command::new(&target)
        .args(["-n", "30", "127.0.0.1"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn shim under test");

    // Sanity: the image really is locked against deletion right now.
    assert!(
        std::fs::remove_file(&target).is_err(),
        "precondition failed: a running image should not be deletable"
    );

    let source = fake_source(&tmp, b"fake-soldr-next-version");
    let result = materialize_executable(&source, &target);

    let _ = child.kill();
    let _ = child.wait();

    let replaced = result.expect("replacing a running shim must succeed");
    assert!(replaced.created);
    assert_eq!(std::fs::read(&target).unwrap(), b"fake-soldr-next-version");
}

#[test]
fn replacing_a_shim_keeps_the_path_readable_for_spawners() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let source = fake_source(&tmp, b"fake-soldr-v1");
    let target = tmp.path().join("rustc");
    materialize_executable(&source, &target).unwrap();

    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let missing = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let observer = {
        let target = target.clone();
        let stop = std::sync::Arc::clone(&stop);
        let missing = std::sync::Arc::clone(&missing);
        std::thread::spawn(move || {
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                // A spawner only ever needs *some* shim at this path.
                if std::fs::metadata(&target).is_err() {
                    missing.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            }
        })
    };

    for generation in 2..40u8 {
        let bytes = format!("fake-soldr-v{generation}");
        std::fs::remove_file(&source).unwrap();
        std::fs::write(&source, bytes.as_bytes()).unwrap();
        materialize_executable(&source, &target).unwrap();
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    observer.join().unwrap();

    assert_eq!(
        missing.load(std::sync::atomic::Ordering::Relaxed),
        0,
        "shim path disappeared while it was being replaced"
    );
}

#[test]
fn swap_stale_target_restores_the_shim_when_publish_fails() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let target = tmp.path().join("rustc");
    std::fs::write(&target, b"stale-shim").unwrap();
    // A tmp path that does not exist makes the publishing rename fail.
    let missing_tmp = tmp.path().join("never-created");

    let err = swap_stale_target(&missing_tmp, &target).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    assert_eq!(
        std::fs::read(&target).unwrap(),
        b"stale-shim",
        "a failed publish must leave the previous shim in place"
    );
}

#[test]
fn stale_paths_are_unique_and_swept() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let target = tmp.path().join("rustc");
    let mut paths = std::collections::HashSet::new();
    for _ in 0..256 {
        assert!(paths.insert(stale_path_for(&target)));
    }
    for path in &paths {
        std::fs::write(path, b"leftover").unwrap();
    }
    std::fs::write(&target, b"current").unwrap();
    sweep_stale_siblings(&target);
    for path in &paths {
        assert!(!path.exists(), "stale sibling was not swept: {path:?}");
    }
    assert!(target.exists(), "sweep must not remove the live shim");
}

#[test]
fn temporary_paths_are_unique_within_one_process() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let target = tmp.path().join("rustc");
    let mut paths = std::collections::HashSet::new();
    for _ in 0..1_024 {
        assert!(paths.insert(tmp_path_for(&target)));
    }
}

// gh-runner#1235: the placement order, with a fake filesystem that decides
// which operations work.
mod place_file_order {
    use super::*;
    use std::cell::RefCell;

    struct FakeOps {
        hard_link_ok: bool,
        reflink_ok: bool,
        calls: RefCell<Vec<&'static str>>,
    }

    impl FakeOps {
        fn new(hard_link_ok: bool, reflink_ok: bool) -> Self {
            Self {
                hard_link_ok,
                reflink_ok,
                calls: RefCell::new(Vec::new()),
            }
        }
    }

    fn fail() -> std::io::Result<()> {
        Err(std::io::Error::from_raw_os_error(18)) // EXDEV
    }

    impl LinkOps for FakeOps {
        fn hard_link(&self, _: &Path, _: &Path) -> std::io::Result<()> {
            self.calls.borrow_mut().push("hard_link");
            if self.hard_link_ok {
                Ok(())
            } else {
                fail()
            }
        }
        fn reflink(&self, _: &Path, _: &Path) -> std::io::Result<()> {
            self.calls.borrow_mut().push("reflink");
            if self.reflink_ok {
                Ok(())
            } else {
                fail()
            }
        }
        fn copy(&self, _: &Path, _: &Path) -> std::io::Result<()> {
            self.calls.borrow_mut().push("copy");
            Ok(())
        }
    }

    fn run(hard_link_ok: bool, reflink_ok: bool) -> (crate::core::LinkMode, Vec<&'static str>) {
        let ops = FakeOps::new(hard_link_ok, reflink_ok);
        let mode = place_file(&ops, Path::new("/s"), Path::new("/t")).unwrap();
        (mode, ops.calls.into_inner())
    }

    #[test]
    fn a_hardlink_is_preferred_and_nothing_else_is_tried() {
        assert_eq!(run(true, true), (LINK_MODE_HARDLINK, vec!["hard_link"]));
    }

    #[test]
    fn across_mounts_of_one_filesystem_a_reflink_replaces_the_copy() {
        assert_eq!(
            run(false, true),
            (LINK_MODE_REFLINK, vec!["hard_link", "reflink"])
        );
    }

    #[test]
    fn a_copy_is_the_last_resort() {
        assert_eq!(
            run(false, false),
            (LINK_MODE_COPY, vec!["hard_link", "reflink", "copy"])
        );
    }

    fn unix() -> bool {
        crate::platform::host::facts::os() != crate::platform::host::facts::HostOs::Windows
    }

    /// Stands in for the tool behind a shim: the tests below run this test
    /// binary through a shim and select this function by name.
    #[test]
    fn shim_probe_child() {
        let args: Vec<String> = std::env::args().skip(1).collect();
        // The mode is one more (unmatched) filter argument.
        let Some(mode) = args.iter().find(|arg| arg.starts_with("probe-")) else {
            return;
        };
        let env: std::collections::HashMap<_, _> = crate::core::snapshot_vars().collect();
        println!("HYPHEN={:?}", env.get("CARGO_BIN_EXE_my-bin"));
        println!("ARGS={args:?}");
        match mode.as_str() {
            "probe-abort" => std::process::abort(),
            _ => std::process::exit(7),
        }
    }

    /// The binary behind the cache can be moved, upgraded or deleted while the
    /// cache lives on.
    #[test]
    fn a_stale_or_dangling_shim_link_is_replaced() {
        if !unix() {
            return;
        }
        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let [old, new] = ["old-soldr", "new-soldr"].map(|name| {
            let path = root.join(name);
            std::fs::write(&path, name).unwrap();
            path
        });
        let target = root.join("shims").join("rustc");
        let install = |source: &Path| {
            materialize_multicall_shim_with_ops(&FakeOps::new(false, false), source, &target)
        };
        install(&old).unwrap();

        // Outdated: the old binary still exists, another one is running.
        assert!(!shim_matches(&target, &new).unwrap());
        assert!(install(&new).unwrap().created);
        assert_eq!(std::fs::read_link(&target).unwrap(), new);

        // Dangling: the linked binary is gone.
        std::fs::remove_file(&new).unwrap();
        assert!(!shim_matches(&target, &new).unwrap());
        assert!(install(&new).is_err(), "no link to a missing binary");
        assert!(install(&old).unwrap().created);
        assert_eq!(std::fs::read_link(&target).unwrap(), old);
    }

    /// exFAT and some SMB mounts have no symlinks either.
    #[test]
    fn a_failed_symlink_falls_back_to_a_working_copy() {
        if !unix() {
            return;
        }
        struct NoLinks;
        impl LinkOps for NoLinks {
            fn hard_link(&self, _: &Path, _: &Path) -> std::io::Result<()> {
                Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
            }
            fn reflink(&self, _: &Path, _: &Path) -> std::io::Result<()> {
                Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
            }
            fn copy(&self, source: &Path, tmp: &Path) -> std::io::Result<()> {
                std::fs::copy(source, tmp).map(|_| ())
            }
            fn symlink(&self, _: &str, _: &Path) -> std::io::Result<()> {
                Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
            }
        }
        let source = std::fs::canonicalize(std::env::current_exe().unwrap()).unwrap();
        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let target = tmp.path().join("shims").join("rustc");

        let result = materialize_multicall_shim_with_ops(&NoLinks, &source, &target).unwrap();

        assert_eq!(result.link_mode, LINK_MODE_COPY);
        assert!(std::fs::read_link(&target).is_err());
        let mut command = std::process::Command::new(&target);
        command.args([PROBE, "--exact", "--nocapture", "probe-exit"]);
        let out = soldr_core::test_util::output_staged(&mut command).expect("run copied shim");
        assert_eq!(out.status.code(), Some(7));
    }

    const PROBE: &str = "shim_materialize::tests::place_file_order::shim_probe_child";

    /// soldr#5287: without a hard link or reflink, a shim must still not go
    /// through `/bin/sh`. `dash` drops environment names that are not shell
    /// identifiers, which loses every `CARGO_BIN_EXE_<hyphenated-bin>`
    /// between Cargo and rustc.
    #[test]
    fn cross_mount_shims_pass_env_args_and_exit_status_to_the_tool() {
        use crate::core::env_family::{CommandTargetEnvExt, EnvFamily};
        if !unix() {
            return;
        }
        let source = std::fs::canonicalize(std::env::current_exe().unwrap()).unwrap();
        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        for tool in [
            "rustc",
            "cargo",
            "rustdoc",
            "rustfmt",
            "clippy-driver",
            "rustup",
            "soldr-dylint",
        ] {
            let target = tmp.path().join("shims").join(tool);
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            // What 0.9.69 left behind must be replaced, not reused.
            crate::shim_dir::write_trampoline_shim(&target, &source).unwrap();
            assert!(!shim_matches(&target, &source).unwrap(), "{tool}");

            let ops = FakeOps::new(false, false);
            let first = materialize_multicall_shim_with_ops(&ops, &source, &target).unwrap();
            assert!(first.created, "{tool}");
            assert_eq!(std::fs::read_link(&target).unwrap(), source, "{tool}");
            assert!(!ops.calls.borrow().contains(&"copy"), "{tool}");
            let second = materialize_multicall_shim_with_ops(&ops, &source, &target).unwrap();
            assert!(!second.created, "{tool}");
            assert!(shim_matches(&target, &source).unwrap(), "{tool}");

            let hyphenated = EnvFamily::CargoBinExe.with_segment("my-bin");
            let run = |mode: &str| {
                let mut command = std::process::Command::new(&target);
                command
                    .args([PROBE, "--exact", "--nocapture", "a b", r#"q"u'o$te"#, mode])
                    .env_target(&hyphenated, "/x y/my-bin");
                soldr_core::test_util::output_staged(&mut command).expect("run shim")
            };
            let out = run("probe-exit");
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert_eq!(out.status.code(), Some(7), "{tool}: {stdout}");
            assert!(
                stdout.contains(r#"HYPHEN=Some("/x y/my-bin")"#),
                "{tool}: {stdout}"
            );
            assert!(stdout.contains(r#""a b", "q\"u'o$te""#), "{tool}: {stdout}");
            // Killed by a signal: no exit code, nothing in between to translate it.
            assert_eq!(run("probe-abort").status.code(), None, "{tool}");
        }
    }
}

/// POSIX `rename` does nothing when both names are already one inode, which
/// is what two publishers of the same source produce (soldr#5977).
#[test]
fn publishing_onto_the_same_inode_leaves_no_temp_name() {
    struct Raced<'a>(&'a Path);
    impl LinkOps for Raced<'_> {
        fn hard_link(&self, source: &Path, tmp: &Path) -> std::io::Result<()> {
            std::fs::hard_link(source, tmp)?;
            std::fs::hard_link(source, self.0)
        }
        fn reflink(&self, _: &Path, _: &Path) -> std::io::Result<()> {
            Err(std::io::ErrorKind::Unsupported.into())
        }
        fn copy(&self, _: &Path, _: &Path) -> std::io::Result<()> {
            Err(std::io::ErrorKind::Unsupported.into())
        }
    }
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let source = fake_source(&tmp, b"soldr");
    let shims = tmp.path().join("shims");
    std::fs::create_dir_all(&shims).unwrap();
    let target = shims.join("clang");

    materialize_multicall_shim_with_ops(&Raced(&target), &source, &target).unwrap();

    let left: Vec<_> = std::fs::read_dir(&shims)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(left.len(), 2, "the shim and its memo only: {left:?}");
    assert!(executable_matches(&target, &source).unwrap());
}

/// A publisher that died leaves its temp name; a live one still needs it.
#[test]
fn temp_names_of_dead_publishers_are_swept_after_the_grace_period() {
    // Only Unix can tell how long a hard-linked name has existed.
    if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
        return;
    }
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let target = tmp.path().join("clang");
    // No process can have this pid.
    let dead = tmp.path().join("clang.tmp.2147483646-1-0");
    let live = tmp
        .path()
        .join(format!("clang.tmp.{}-1-0", std::process::id()));
    let unparsed = tmp.path().join("clang.tmp.notes");
    for path in [&dead, &live, &unparsed] {
        std::fs::write(path, b"soldr").unwrap();
    }
    let now = std::time::SystemTime::now();

    sweep_dead_temporaries(&target, now);
    assert!(dead.exists(), "younger than the grace period");

    sweep_dead_temporaries(&target, now + std::time::Duration::from_secs(2 * 60 * 60));
    assert!(!dead.exists());
    assert!(live.exists() && unparsed.exists());
}
