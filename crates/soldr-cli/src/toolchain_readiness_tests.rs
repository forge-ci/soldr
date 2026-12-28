use super::*;

#[test]
fn bare_channel_appends_host_triple() {
    assert_eq!(
        toolchain_dir_name("1.95.0", "x86_64-unknown-linux-gnu"),
        "1.95.0-x86_64-unknown-linux-gnu"
    );
    assert_eq!(
        toolchain_dir_name("nightly-2026-04-16", "aarch64-apple-darwin"),
        "nightly-2026-04-16-aarch64-apple-darwin"
    );
}

#[test]
fn host_qualified_channel_maps_to_itself() {
    assert_eq!(
        toolchain_dir_name("1.95.0-x86_64-pc-windows-msvc", "x86_64-pc-windows-msvc"),
        "1.95.0-x86_64-pc-windows-msvc"
    );
}

#[test]
fn empty_host_keeps_bare_channel() {
    // platform::host::facts::triple() yields "" on an unsupported host;
    // the probe then simply misses and the caller runs the idempotent
    // install rather than constructing a bogus "<channel>-" name.
    assert_eq!(toolchain_dir_name("1.95.0", ""), "1.95.0");
}

#[test]
fn classification_matrix() {
    assert_eq!(
        classify(ToolchainDirProbes {
            dir_exists: false,
            channel_manifest_exists: false,
            rustc_exists: false,
            host_std_exists: true,
        }),
        ToolchainReadiness::Missing
    );
    assert_eq!(
        classify(ToolchainDirProbes {
            dir_exists: true,
            channel_manifest_exists: false,
            rustc_exists: false,
            host_std_exists: true,
        }),
        ToolchainReadiness::Partial(MissingToolchainEvidence {
            channel_manifest: true,
            native_rustc: true,
            host_std: false,
            component_state: false,
        })
    );
    assert_eq!(
        classify(ToolchainDirProbes {
            dir_exists: true,
            channel_manifest_exists: false,
            rustc_exists: true,
            host_std_exists: true,
        }),
        ToolchainReadiness::Partial(MissingToolchainEvidence {
            channel_manifest: true,
            native_rustc: false,
            host_std: false,
            component_state: false,
        })
    );
    assert_eq!(
        classify(ToolchainDirProbes {
            dir_exists: true,
            channel_manifest_exists: true,
            rustc_exists: false,
            host_std_exists: true,
        }),
        ToolchainReadiness::Partial(MissingToolchainEvidence {
            channel_manifest: false,
            native_rustc: true,
            host_std: false,
            component_state: false,
        })
    );
    assert_eq!(
        classify(ToolchainDirProbes {
            dir_exists: true,
            channel_manifest_exists: true,
            rustc_exists: true,
            host_std_exists: true,
        }),
        ToolchainReadiness::Ready
    );
}

#[test]
fn probe_reports_missing_partial_and_ready() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let home = temp.path();
    let host = "x86_64-unknown-linux-gnu";
    // The std check applies only to a directory named for the running host.
    let judged = crate::pyo3_detect::host_triple() == host;

    assert_eq!(
        probe_toolchain_state(home, "1.95.0", host),
        ToolchainReadiness::Missing
    );

    // The wedge signature from soldr#2618: component manifests landed,
    // but neither channel manifest nor rustc did.
    let toolchain = home
        .join("toolchains")
        .join("1.95.0-x86_64-unknown-linux-gnu");
    std::fs::create_dir_all(toolchain.join("lib").join("rustlib")).expect("mkdir");
    std::fs::write(
        toolchain
            .join("lib")
            .join("rustlib")
            .join("manifest-rust-std-x86_64-unknown-linux-gnu"),
        b"",
    )
    .expect("write manifest");
    assert_eq!(
        probe_toolchain_state(home, "1.95.0", host),
        ToolchainReadiness::Partial(MissingToolchainEvidence {
            channel_manifest: true,
            native_rustc: true,
            host_std: judged,
            component_state: false,
        })
    );

    let bin = toolchain.join("bin");
    std::fs::create_dir_all(&bin).expect("mkdir bin");
    let rustc =
        if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
            bin.join("rustc.exe")
        } else {
            bin.join("rustc")
        };
    std::fs::write(&rustc, b"").expect("write rustc");
    assert_eq!(
        probe_toolchain_state(home, "1.95.0", host),
        ToolchainReadiness::Partial(MissingToolchainEvidence {
            channel_manifest: true,
            native_rustc: false,
            host_std: judged,
            component_state: false,
        })
    );
    std::fs::write(
        toolchain.join(TOOLCHAIN_CHANNEL_MANIFEST),
        b"manifest-version = '2'\n",
    )
    .expect("write channel manifest");
    // Base evidence alone is not enough on the running host: std is required.
    if judged {
        assert_eq!(
            probe_toolchain_state(home, "1.95.0", host),
            ToolchainReadiness::Partial(MissingToolchainEvidence {
                channel_manifest: false,
                native_rustc: false,
                host_std: true,
                component_state: false,
            })
        );
    }
    let std_lib = toolchain.join("lib/rustlib").join(host).join("lib");
    std::fs::create_dir_all(&std_lib).expect("mkdir std lib");
    std::fs::write(std_lib.join("libcore-0123456789abcdef.rlib"), b"").expect("libcore");
    std::fs::write(std_lib.join("libstd-0123456789abcdef.rlib"), b"").expect("libstd");
    assert_eq!(
        probe_toolchain_state(home, "1.95.0", host),
        ToolchainReadiness::Ready
    );
}

#[test]
fn caller_selected_partial_toolchain_has_non_destructive_recovery_guidance() {
    let directory = Path::new("/shared-rustup/toolchains/1.95.0-host");
    let error = shared_home_partial_toolchain_error(
        "1.95.0",
        directory,
        MissingToolchainEvidence {
            channel_manifest: true,
            native_rustc: false,
            host_std: false,
            component_state: false,
        },
    )
    .to_string();

    assert!(error.contains(TOOLCHAIN_CHANNEL_MANIFEST), "{error}");
    assert!(error.contains(&directory.display().to_string()), "{error}");
    assert!(
        error.contains("will not uninstall or reinstall it automatically"),
        "{error}"
    );
    let manager = ["rust", "up"].concat();
    assert!(
        error.contains(&format!("soldr {manager} toolchain uninstall 1.95.0")),
        "{error}"
    );
    assert!(error.contains("soldr toolchain install"), "{error}");
}

/// An interrupted `rustup toolchain install` leaves a directory that
/// `rustup toolchain list` reports as installed but that has no channel
/// manifest; `rustup component add` then fails with "missing manifest in
/// toolchain". The Dylint Cache Acceptance lane went red on exactly this.
#[test]
fn listed_toolchain_without_channel_manifest_is_not_trusted() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let home = temp.path();
    let name = "nightly-2026-08-15-x86_64-unknown-linux-gnu";
    let toolchain = home.join("toolchains").join(name);
    std::fs::create_dir_all(toolchain.join("bin")).expect("mkdir bin");
    std::fs::write(native_rustc_path(&toolchain), b"").expect("rustc");

    assert!(
        listed_toolchain_needs_reinstall(home, name, false).expect("managed home"),
        "a partial tree in the managed home must be reinstalled"
    );
    let error = listed_toolchain_needs_reinstall(home, name, true)
        .expect_err("a caller-selected home is reported, not removed")
        .to_string();
    assert!(error.contains(TOOLCHAIN_CHANNEL_MANIFEST), "{error}");

    let manifest = toolchain.join(TOOLCHAIN_CHANNEL_MANIFEST);
    std::fs::create_dir_all(manifest.parent().expect("parent")).expect("mkdir rustlib");
    std::fs::write(&manifest, b"").expect("manifest");
    assert!(!listed_toolchain_needs_reinstall(home, name, true).expect("complete toolchain"));
    assert!(!listed_toolchain_needs_reinstall(home, "absent", true).expect("absent toolchain"));
}

/// soldr#4835: N concurrent provisioners of one home run rustup one at a time,
/// install once, and never uninstall a toolchain a sibling is installing.
/// Threads contend on the lock file exactly as separate processes do.
#[test]
fn concurrent_pinned_installs_are_serialized_and_install_once() {
    // The stub rustup is a POSIX shell script.
    if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
        return;
    }

    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let home = temp.path().join("rustup");
    let log = temp.path().join("rustup.log");
    let busy = temp.path().join("busy");
    let channel = "1.50.0";
    let host = crate::pyo3_detect::host_triple();
    let toolchain = home.join("toolchains").join(format!("{channel}-{host}"));
    let std_lib = toolchain.join("lib/rustlib").join(host).join("lib");
    // A fake rustup that takes a non-atomic 300 ms to build a Ready toolchain
    // (directory first, rustc last), and records any overlapping invocation.
    let script = format!(
        "#!/bin/sh\n\
         if ! mkdir '{busy}' 2>/dev/null; then echo OVERLAP >> '{log}'; fi\n\
         echo \"RUN $*\" >> '{log}'\n\
         case \"$1 $2\" in\n\
         'toolchain install')\n\
           mkdir -p '{toolchain}/bin' '{std_lib}'\n\
           sleep 0.3\n\
           : > '{toolchain}/lib/rustlib/multirust-channel-manifest.toml'\n\
           : > '{std_lib}/libcore-0.rlib'\n\
           : > '{std_lib}/libstd-0.rlib'\n\
           : > '{toolchain}/bin/rustc'\n\
           ;;\n\
         'toolchain uninstall') rm -rf '{toolchain}' ;;\n\
         esac\n\
         rmdir '{busy}' 2>/dev/null\n\
         exit 0\n",
        busy = busy.display(),
        log = log.display(),
        toolchain = toolchain.display(),
        std_lib = std_lib.display(),
    );
    let fake = temp.path().join("fake-rustup");
    std::fs::write(&fake, script).unwrap();
    crate::platform::fs::permissions::make_executable(&fake).unwrap();
    let _lock = crate::TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _rustup = crate::EnvVarGuard::set(crate::core::EnvKey::SoldrTestRustupBin, &fake);

    let workers: Vec<_> = (0..6)
        .map(|_| {
            let home = home.clone();
            std::thread::spawn(move || ensure_toolchain_installed_at(&home, channel, host))
        })
        .collect();
    for worker in workers {
        worker.join().unwrap().unwrap();
    }

    let recorded = std::fs::read_to_string(&log).unwrap();
    assert!(!recorded.contains("OVERLAP"), "{recorded}");
    assert!(!recorded.contains("toolchain uninstall"), "{recorded}");
    assert_eq!(
        recorded.matches("RUN toolchain install").count(),
        1,
        "{recorded}"
    );
    assert_eq!(
        probe_toolchain_state(&home, channel, host),
        ToolchainReadiness::Ready
    );
}

/// A complete rustup-shaped install for `host` under `home`.
fn rustup_shaped_toolchain(home: &Path, name: &str, host: &str) -> PathBuf {
    let dir = home.join("toolchains").join(name);
    let rustlib = dir.join("lib/rustlib");
    let std_lib = format!("lib/rustlib/{host}/lib");
    let components = [
        (format!("rustc-{host}"), vec!["bin/rustc".to_owned()]),
        (format!("cargo-{host}"), vec!["bin/cargo".to_owned()]),
        (
            format!("rust-std-{host}"),
            vec![
                format!("{std_lib}/libcore-0.rlib"),
                format!("{std_lib}/libstd-0.rlib"),
            ],
        ),
    ];
    std::fs::create_dir_all(&rustlib).unwrap();
    let mut listed = String::new();
    for (component, files) in &components {
        listed.push_str(component);
        listed.push('\n');
        let mut manifest = String::new();
        for file in files {
            let path = dir.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"x").unwrap();
            manifest.push_str(&format!("file:{file}\n"));
        }
        std::fs::write(rustlib.join(format!("manifest-{component}")), manifest).unwrap();
    }
    std::fs::write(rustlib.join("components"), listed).unwrap();
    std::fs::write(rustlib.join("multirust-channel-manifest.toml"), b"").unwrap();
    std::fs::write(rustlib.join("multirust-config.toml"), b"").unwrap();
    dir
}

/// soldr#4840: the half-installs that used to read as Ready are defects, and
/// `classify_toolchain_dir` and `listed_toolchain_needs_reinstall` agree on
/// every fixture (they used to disagree, which defeated the provision memo).
#[test]
fn half_installs_are_not_ready_and_the_predicates_agree() {
    // The stub rustup is a POSIX shell script.
    if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
        return;
    }
    let host = crate::pyo3_detect::host_triple();
    let name = format!("1.50.0-{host}");
    type Damage = fn(&Path, &str);
    let shallow: [(&str, Damage); 3] = [
        ("listed component without a manifest", |dir, host| {
            std::fs::remove_file(dir.join(format!("lib/rustlib/manifest-rust-std-{host}")))
                .unwrap();
        }),
        ("no bin/cargo", |dir, _| {
            std::fs::remove_file(dir.join("bin/cargo")).unwrap();
        }),
        ("no multirust-config.toml", |dir, _| {
            std::fs::remove_file(dir.join("lib/rustlib/multirust-config.toml")).unwrap();
        }),
    ];

    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let intact = rustup_shaped_toolchain(temp.path(), &name, host);
    assert_eq!(classify_toolchain_dir(&intact), ToolchainReadiness::Ready);
    assert!(!listed_toolchain_needs_reinstall(temp.path(), &name, false).unwrap());

    for (what, damage) in shallow {
        let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let dir = rustup_shaped_toolchain(temp.path(), &name, host);
        damage(&dir, host);
        let ToolchainReadiness::Partial(missing) = classify_toolchain_dir(&dir) else {
            panic!("{what}: must not be Ready");
        };
        assert!(missing.component_state, "{what}");
        assert!(
            listed_toolchain_needs_reinstall(temp.path(), &name, false).unwrap(),
            "{what}: the two predicates must agree"
        );
        assert!(
            listed_toolchain_needs_reinstall(temp.path(), &name, true).is_err(),
            "{what}: a caller-selected home is reported, not repaired"
        );
    }

    // A file a manifest lists is gone: only the deep check sees it.
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let dir = rustup_shaped_toolchain(temp.path(), &name, host);
    std::fs::remove_file(dir.join("bin/cargo")).unwrap();
    std::fs::write(
        dir.join(format!("lib/rustlib/manifest-cargo-{host}")),
        "file:bin/cargo\nfile:share/doc/cargo/LICENSE\n",
    )
    .unwrap();
    std::fs::write(dir.join("bin/cargo"), b"x").unwrap();
    assert_eq!(classify_toolchain_dir(&dir), ToolchainReadiness::Ready);
    assert!(matches!(
        classify_toolchain_dir_at(&dir, VerifyDepth::Deep),
        ToolchainReadiness::Partial(missing) if missing.component_state
    ));
}

/// A stub rustup that logs its argv; `install` is the shell body run for
/// `toolchain install`, and `toolchain uninstall` removes the directory.
fn stub_rustup(temp: &Path, toolchain: &Path, install: &str) -> PathBuf {
    let script = format!(
        "#!/bin/sh\necho \"RUN $*\" >> '{log}'\n\
         case \"$1 $2\" in\n\
         'toolchain install')\n{install}\n;;\n\
         'toolchain uninstall') rm -rf '{toolchain}' ;;\n\
         esac\nexit 0\n",
        log = temp.join("rustup.log").display(),
        toolchain = toolchain.display(),
    );
    let fake = temp.join("fake-rustup");
    std::fs::write(&fake, script).unwrap();
    crate::platform::fs::permissions::make_executable(&fake).unwrap();
    fake
}

/// Shell that builds the same complete tree as [`rustup_shaped_toolchain`].
fn install_complete(toolchain: &Path, host: &str) -> String {
    let lib = format!("lib/rustlib/{host}/lib");
    format!(
        "T='{t}'; mkdir -p \"$T/bin\" \"$T/{lib}\"\n\
         : > \"$T/bin/rustc\"; : > \"$T/bin/cargo\"\n\
         : > \"$T/{lib}/libcore-0.rlib\"; : > \"$T/{lib}/libstd-0.rlib\"\n\
         printf 'rustc-{host}\\ncargo-{host}\\nrust-std-{host}\\n' > \"$T/lib/rustlib/components\"\n\
         echo file:bin/rustc > \"$T/lib/rustlib/manifest-rustc-{host}\"\n\
         echo file:bin/cargo > \"$T/lib/rustlib/manifest-cargo-{host}\"\n\
         echo file:{lib}/libcore-0.rlib > \"$T/lib/rustlib/manifest-rust-std-{host}\"\n\
         : > \"$T/lib/rustlib/multirust-channel-manifest.toml\"\n\
         : > \"$T/lib/rustlib/multirust-config.toml\"",
        t = toolchain.display(),
    )
}

/// soldr#4841: a defective toolchain in a home Soldr owns is uninstalled and
/// reinstalled, and ends Ready at deep depth; one in a caller-selected home
/// is reported with the named defect and nothing is run.
#[test]
fn a_defective_toolchain_is_reinstalled_only_in_a_home_soldr_owns() {
    // The stub rustup is a POSIX shell script.
    if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
        return;
    }
    let host = crate::pyo3_detect::host_triple();
    let channel = "1.50.0";
    let name = format!("{channel}-{host}");
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let home = temp.path().join("rustup");
    let dir = rustup_shaped_toolchain(&home, &name, host);
    std::fs::remove_file(dir.join("lib/rustlib/multirust-config.toml")).unwrap();
    let log = temp.path().join("rustup.log");
    let fake = stub_rustup(temp.path(), &dir, &install_complete(&dir, host));
    let _lock = crate::TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _rustup = crate::EnvVarGuard::set(crate::core::EnvKey::SoldrTestRustupBin, &fake);
    let _home = crate::EnvVarGuard::restore_on_drop(crate::core::EnvKey::RustupHome);

    crate::core::EnvKey::RustupHome.set_var(&home);
    let error = ensure_toolchain_installed_at(&home, channel, host).unwrap_err();
    assert!(
        error.to_string().contains("multirust-config.toml"),
        "{error}"
    );
    assert!(error.to_string().contains("caller-selected"), "{error}");
    assert!(!log.exists(), "a caller-selected home is never mutated");

    crate::core::EnvKey::RustupHome.remove_var();
    ensure_toolchain_installed_at(&home, channel, host).unwrap();
    let recorded = std::fs::read_to_string(&log).unwrap();
    let runs: Vec<&str> = recorded.lines().collect();
    assert_eq!(runs.len(), 2, "{recorded}");
    assert!(
        runs[0].starts_with("RUN toolchain uninstall 1.50.0"),
        "{recorded}"
    );
    assert!(
        runs[1].starts_with("RUN toolchain install 1.50.0"),
        "{recorded}"
    );
    assert_eq!(
        classify_toolchain_dir_at(&dir, VerifyDepth::Deep),
        ToolchainReadiness::Ready
    );
}

/// soldr#4841: a transient rustup failure is retried once; any other failure
/// is not retried.
#[test]
fn a_transient_install_failure_is_retried_once_and_others_are_not() {
    // The stub rustup is a POSIX shell script.
    if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
        return;
    }
    let _lock = crate::TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let host = crate::pyo3_detect::host_triple();
    let channel = "1.50.0";
    let _home = crate::EnvVarGuard::remove(crate::core::EnvKey::RustupHome);
    let _rustup_restore =
        crate::EnvVarGuard::restore_on_drop(crate::core::EnvKey::SoldrTestRustupBin);
    for (stderr, expected_runs, succeeds) in [
        (
            "error: could not rename downloaded file from 'a' to 'b'",
            2,
            true,
        ),
        ("error: toolchain '1.50.0' is not installable", 1, false),
    ] {
        let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let home = temp.path().join("rustup");
        let dir = home.join("toolchains").join(format!("{channel}-{host}"));
        let first = temp.path().join("first-attempt-done");
        // Fail the first attempt with `stderr`; succeed on any later one.
        let install = format!(
            "if [ ! -e '{first}' ]; then : > '{first}'; echo \"{stderr}\" >&2; exit 1; fi\n{ok}",
            first = first.display(),
            ok = install_complete(&dir, host),
        );
        let fake = stub_rustup(temp.path(), &dir, &install);
        crate::core::EnvKey::SoldrTestRustupBin.set_var(&fake);

        let result = ensure_toolchain_installed_at(&home, channel, host);
        assert_eq!(result.is_ok(), succeeds, "{stderr}: {result:?}");
        let recorded = std::fs::read_to_string(temp.path().join("rustup.log")).unwrap();
        assert_eq!(
            recorded.matches("RUN toolchain install").count(),
            expected_runs,
            "{stderr}: {recorded}"
        );
    }
    assert!(is_transient_rustup_failure(
        "error: Connection reset by peer"
    ));
    assert!(!is_transient_rustup_failure(
        "error: component 'rust-std' is unavailable"
    ));
}

fn search_of(
    candidates: &[(&Path, crate::core::toolchain_homes::HomeOrigin)],
    install: usize,
) -> RustupHomeSearch {
    let homes: Vec<_> = candidates
        .iter()
        .map(|(path, origin)| crate::core::toolchain_homes::Resolved {
            value: path.to_path_buf(),
            origin: *origin,
        })
        .collect();
    RustupHomeSearch {
        install: homes[install].clone(),
        candidates: homes,
    }
}

/// soldr#4855: a complete toolchain in the standard home is used where it
/// is; nothing is installed into the empty managed home. A defective one is
/// passed over, left untouched, and the managed home is installed into.
#[test]
fn an_installed_toolchain_is_found_before_anything_is_fetched() {
    // The stub rustup is a POSIX shell script.
    if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
        return;
    }
    let _lock = crate::TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    use crate::core::toolchain_homes::HomeOrigin;
    let host = crate::pyo3_detect::host_triple();
    let channel = "1.50.0";
    let name = format!("{channel}-{host}");
    let _home = crate::EnvVarGuard::remove(crate::core::EnvKey::RustupHome);
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let managed = temp.path().join("managed");
    let standard = temp.path().join("standard");
    let log = temp.path().join("rustup.log");
    let managed_dir = managed.join("toolchains").join(&name);
    let fake = stub_rustup(
        temp.path(),
        &managed_dir,
        &install_complete(&managed_dir, host),
    );
    let _rustup = crate::EnvVarGuard::set(crate::core::EnvKey::SoldrTestRustupBin, &fake);
    let search = search_of(
        &[
            (&managed, HomeOrigin::Managed),
            (&standard, HomeOrigin::UserDefault),
        ],
        0,
    );

    // Complete in the standard home: found, nothing run.
    let standard_dir = rustup_shaped_toolchain(&standard, &name, host);
    ensure_toolchain_in_search(&search, channel, host).unwrap();
    assert!(!log.exists(), "nothing may be installed");
    assert_eq!(serving_rustup_home(&search, channel, host), standard);

    // Defective in the standard home: skipped and left as it is; the
    // managed home is installed into and then serves.
    std::fs::remove_file(standard_dir.join("lib/rustlib/multirust-config.toml")).unwrap();
    ensure_toolchain_in_search(&search, channel, host).unwrap();
    let recorded = std::fs::read_to_string(&log).unwrap();
    assert_eq!(
        recorded.matches("RUN toolchain install").count(),
        1,
        "{recorded}"
    );
    assert!(!recorded.contains("uninstall"), "{recorded}");
    assert!(standard_dir.join("bin/rustc").is_file());
    assert!(!standard_dir
        .join("lib/rustlib/multirust-config.toml")
        .exists());
    assert_eq!(serving_rustup_home(&search, channel, host), managed);
}

/// soldr#4855: with an explicit home, soldr looks only there. An empty
/// override gets the install even though another home has the toolchain.
#[test]
fn an_explicit_home_is_the_only_home_searched() {
    // The stub rustup is a POSIX shell script.
    if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
        return;
    }
    let _lock = crate::TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    use crate::core::toolchain_homes::HomeOrigin;
    let host = crate::pyo3_detect::host_triple();
    let channel = "1.50.0";
    let name = format!("{channel}-{host}");
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let explicit = temp.path().join("explicit");
    let standard = temp.path().join("standard");
    rustup_shaped_toolchain(&standard, &name, host);
    let explicit_dir = explicit.join("toolchains").join(&name);
    let fake = stub_rustup(
        temp.path(),
        &explicit_dir,
        &install_complete(&explicit_dir, host),
    );
    let _rustup = crate::EnvVarGuard::set(crate::core::EnvKey::SoldrTestRustupBin, &fake);
    let _home = crate::EnvVarGuard::set(crate::core::EnvKey::RustupHome, &explicit);

    let paths = SoldrPaths::with_root(temp.path().join("soldr"));
    let search = RustupHomeSearch::resolve(
        &ToolchainEnv::from_process(),
        &paths,
        None,
        Some(&standard.parent().unwrap().join("user")),
    );
    assert_eq!(search.candidates.len(), 1);
    assert_eq!(search.install.origin, HomeOrigin::Env);
    ensure_toolchain_in_search(&search, channel, host).unwrap();
    let recorded = std::fs::read_to_string(temp.path().join("rustup.log")).unwrap();
    assert_eq!(
        recorded.matches("RUN toolchain install").count(),
        1,
        "{recorded}"
    );
    assert!(explicit_dir.join("bin/rustc").is_file());

    // Present in the explicit home: found, nothing more is run.
    ensure_toolchain_in_search(&search, channel, host).unwrap();
    let again = std::fs::read_to_string(temp.path().join("rustup.log")).unwrap();
    assert_eq!(again, recorded);
}

#[test]
fn ensure_pinned_toolchain_installed_prefers_rustup_toolchain_env_over_manifest() {
    // The stub rustup is a POSIX shell script.
    if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
        return;
    }
    let _lock = crate::TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let host = crate::pyo3_detect::host_triple();
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let project = temp.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(
        project.join("rust-toolchain.toml"),
        "[toolchain]\nchannel = \"1.94.1\"\n",
    )
    .unwrap();

    let home = temp.path().join("rustup");
    // Pinned manifest channel is already Ready; explicit RUSTUP_TOOLCHAIN is missing.
    rustup_shaped_toolchain(&home, &format!("1.94.1-{host}"), host);
    let explicit_dir = home.join("toolchains").join(format!("1.99.0-{host}"));
    let fake = stub_rustup(
        temp.path(),
        &explicit_dir,
        &install_complete(&explicit_dir, host),
    );

    let _cwd = crate::CwdGuard::enter(&project);
    let _rustup = crate::EnvVarGuard::set(crate::core::EnvKey::SoldrTestRustupBin, &fake);
    let _rh = crate::EnvVarGuard::set(crate::core::EnvKey::RustupHome, &home);
    let _rt = crate::EnvVarGuard::set(crate::core::EnvKey::RustupToolchain, "1.99.0");
    let _root = crate::EnvVarGuard::set(
        crate::core::EnvKey::SoldrCacheDir,
        temp.path().join("soldr-root"),
    );

    ensure_pinned_toolchain_installed().expect("explicit toolchain install");

    let recorded = std::fs::read_to_string(temp.path().join("rustup.log"))
        .expect("RUSTUP_TOOLCHAIN must trigger install instead of reusing pinned manifest channel");
    assert!(
        recorded.contains("RUN toolchain install 1.99.0"),
        "expected install for RUSTUP_TOOLCHAIN=1.99.0, got: {recorded}"
    );
    assert_eq!(
        probe_toolchain_state(&home, "1.99.0", host),
        ToolchainReadiness::Ready
    );
}

#[test]
fn resolve_effective_channel_prefers_rustup_toolchain_over_manifest() {
    let explicit = ToolchainEnv {
        rustup_toolchain: Some("1.99.0".into()),
        ..ToolchainEnv::default()
    };
    assert_eq!(
        resolve_effective_channel(&explicit, Some("1.94.1".to_string())).as_deref(),
        Some("1.99.0")
    );
    assert_eq!(
        resolve_effective_channel(&explicit, None).as_deref(),
        Some("1.99.0")
    );

    let empty = ToolchainEnv {
        rustup_toolchain: Some(std::ffi::OsString::new()),
        ..ToolchainEnv::default()
    };
    assert_eq!(
        resolve_effective_channel(&empty, Some("1.94.1".to_string())).as_deref(),
        Some("1.94.1")
    );

    let unset = ToolchainEnv::default();
    assert_eq!(
        resolve_effective_channel(&unset, Some("1.94.1".to_string())).as_deref(),
        Some("1.94.1")
    );
    assert_eq!(resolve_effective_channel(&unset, None), None);
}
