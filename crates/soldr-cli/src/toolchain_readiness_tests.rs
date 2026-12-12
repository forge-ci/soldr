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
        classify(false, false, false, true),
        ToolchainReadiness::Missing
    );
    assert_eq!(
        classify(true, false, false, true),
        ToolchainReadiness::Partial(MissingToolchainEvidence {
            channel_manifest: true,
            native_rustc: true,
            host_std: false,
        })
    );
    assert_eq!(
        classify(true, false, true, true),
        ToolchainReadiness::Partial(MissingToolchainEvidence {
            channel_manifest: true,
            native_rustc: false,
            host_std: false,
        })
    );
    assert_eq!(
        classify(true, true, false, true),
        ToolchainReadiness::Partial(MissingToolchainEvidence {
            channel_manifest: false,
            native_rustc: true,
            host_std: false,
        })
    );
    assert_eq!(classify(true, true, true, true), ToolchainReadiness::Ready);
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
#[cfg(unix)]
#[test]
fn concurrent_pinned_installs_are_serialized_and_install_once() {
    use std::os::unix::fs::PermissionsExt;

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
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    // Nextest runs each test in its own process, so this is not shared.
    std::env::set_var(crate::TEST_RUSTUP_BIN_ENV_VAR, &fake);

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
