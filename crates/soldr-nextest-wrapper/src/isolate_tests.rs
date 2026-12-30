use super::*;

fn env_of(command: &Command, name: &str) -> Option<PathBuf> {
    command
        .get_envs()
        .find(|(key, _)| *key == name)
        .and_then(|(_, value)| value.map(PathBuf::from))
}

#[test]
fn every_soldr_state_input_points_inside_the_private_root() {
    let base = kernal_api::fs::TemporaryDirectory::new().expect("tmp");
    let root = base.path().join("root");
    std::fs::create_dir_all(&root).expect("root");
    let mut command = Command::new("true");
    apply(&mut command, &root).expect("apply");
    for name in [
        "HOME",
        "SOLDR_CACHE_DIR",
        "XDG_CONFIG_HOME",
        "XDG_CACHE_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
        "XDG_RUNTIME_DIR",
    ] {
        let value = env_of(&command, name).unwrap_or_else(|| panic!("{name} unset"));
        assert!(value.starts_with(&root), "{name}={}", value.display());
        assert!(value.is_dir(), "{name} directory exists");
    }
    assert_eq!(env_of(&command, ISOLATED_ENV), Some(PathBuf::from("1")));
}

#[test]
fn toolchain_homes_are_reached_through_the_private_home_not_exported() {
    let base = kernal_api::fs::TemporaryDirectory::new().expect("tmp");
    let mut command = Command::new("true");
    apply(&mut command, base.path()).expect("apply");
    assert_eq!(env_of(&command, "CARGO_HOME"), None);
    assert_eq!(env_of(&command, "RUSTUP_HOME"), None);
    let home = base.path().join("h");
    for (leaf, resolved) in [
        (".cargo", soldr_core::core::resolve_cargo_home()),
        (".rustup", soldr_core::core::resolve_rustup_home()),
    ] {
        let explicit = (if leaf == ".cargo" {
            EnvKey::CargoHome
        } else {
            EnvKey::RustupHome
        })
        .get_os()
        .is_some_and(|value| !value.is_empty());
        if let Some(resolved) = resolved.filter(|path| path.is_dir() && !explicit) {
            assert_eq!(std::fs::read_link(home.join(leaf)).ok(), Some(resolved));
        }
    }
}

#[test]
fn a_missing_root_fails_instead_of_running_unisolated() {
    let base = kernal_api::fs::TemporaryDirectory::new().expect("tmp");
    let mut command = Command::new("true");
    assert!(apply(&mut command, &base.path().join("absent")).is_err());
}

#[test]
fn outer_routes_shims_and_extraction_cache_are_not_inherited() {
    let base = kernal_api::fs::TemporaryDirectory::new().expect("tmp");
    let mut command = Command::new("true");
    command.env_key(
        soldr_core::core::EnvKey::SoldrBrokerService,
        "soldr-daemon-outer",
    );
    command.env_key(
        soldr_core::core::EnvKey::RustcWrapper,
        "/caller/.soldr/shims/rustc",
    );
    command.env_key(
        soldr_core::core::EnvKey::ForgeCargoMirrorConfig,
        "/opt/runner/cargo-mirror.toml",
    );
    command.env_key(soldr_core::core::EnvKey::ForgeNodeCache, "1");
    command.env_key(
        soldr_core::core::EnvKey::SoldrExtractCacheDir,
        "/caller/shared/extracted",
    );
    command.env_key(
        soldr_core::core::EnvKey::SoldrSharedToolsDir,
        "/caller/shared/tools",
    );
    // soldr#4447: an outer `soldr --no-cache` exports this for its own
    // re-entries; a test's nested soldr must decide caching for itself.
    command.env_key(soldr_core::core::EnvKey::SoldrCacheEnabled, "0");
    command.env_key(soldr_core::core::EnvKey::SoldrGlobalDelegating, "1");
    // A runner image's read-only toolchain lower is outer state too.
    command.env_key(
        soldr_core::core::EnvKey::SoldrToolchainLower,
        "/opt/runner/soldr-lower",
    );
    apply(&mut command, base.path()).expect("apply");
    for name in OUTER_SESSION_ENVS {
        assert!(
            command
                .get_envs()
                .any(|(key, value)| name.matches(key) && value.is_none()),
            "{name:?} is removed"
        );
    }
    assert!(
        command
            .get_envs()
            .any(|(key, value)| key == "SOLDR_CACHE_ENABLED" && value.is_none()),
        "the outer front door's no-cache choice is not inherited"
    );
    assert!(
        command
            .get_envs()
            .any(|(key, value)| key == "SOLDR_GLOBAL_DELEGATING" && value.is_none()),
        "a test starts a fresh invocation even when CI delegated to a newer Soldr"
    );
}

#[test]
fn outer_reentrancy_provenance_is_scrubbed_while_guard_mode_stays_inherited() {
    let base = kernal_api::fs::TemporaryDirectory::new().expect("tmp");
    let mut command = Command::new("true");
    command.env_key(soldr_core::core::EnvKey::InSoldrPid, "46370");
    command.env_key(soldr_core::core::EnvKey::InSoldrRole, "front-door");
    apply(&mut command, base.path()).expect("apply");
    for key in [EnvKey::InSoldrPid, EnvKey::InSoldrRole] {
        assert!(
            command
                .get_envs()
                .any(|(k, value)| key.matches(k) && value.is_none()),
            "outer {} must be scrubbed so tests model fresh roots",
            key.name()
        );
    }
    assert!(
        !command
            .get_envs()
            .any(|(k, _)| EnvKey::SoldrReentrancyGuard.matches(k)),
        "SOLDR_REENTRANCY_GUARD must remain inherited so strict mode still catches real re-entrancy inside tests"
    );
}

#[test]
fn tests_never_delegate_to_a_global_soldr() {
    let base = kernal_api::fs::TemporaryDirectory::new().expect("tmp");
    let mut command = Command::new("true");
    apply(&mut command, base.path()).expect("apply");
    assert!(
        command.get_envs().any(|(key, value)| {
            key == "SOLDR_NO_GLOBAL_DELEGATION" && value == Some(std::ffi::OsStr::new("1"))
        }),
        "a test's soldr is the build under test, not the runner's global one"
    );
}

#[test]
fn path_entries_inside_the_callers_soldr_root_are_dropped() {
    let base = kernal_api::fs::TemporaryDirectory::new().expect("tmp");
    let root = base.path().join(".soldr");
    let shims = root.join("v0.9.49").join("shims");
    std::fs::create_dir_all(&shims).expect("shims");
    let keep = base.path().join("bin");
    std::fs::create_dir_all(&keep).expect("bin");
    let path = std::env::join_paths([shims.as_path(), keep.as_path(), root.join("bin").as_path()])
        .expect("join");
    let stripped = strip_entries_under(&path, &[root]).expect("strip");
    assert_eq!(
        std::env::split_paths(&stripped).collect::<Vec<_>>(),
        vec![keep]
    );
}

/// Unix only: `.config/nextest.toml` runs only Unix tests through this
/// wrapper, and a Windows directory link is not followed by `canonicalize`
/// under every runtime (Wine leaves it unresolved), so the property under
/// test -- a symlinked PATH entry judged by its target -- is a Unix one.
#[test]
fn a_symlinked_path_entry_is_judged_by_its_target() {
    if soldr_platform::host::facts::os() == soldr_platform::host::facts::HostOs::Windows {
        return;
    }
    let base = kernal_api::fs::TemporaryDirectory::new().expect("tmp");
    let root = base.path().join(".soldr");
    let shims = root.join("shims");
    std::fs::create_dir_all(&shims).expect("shims");
    let alias = base.path().join("alias");
    test_child::link_dir(&shims, &alias).expect("link");
    let stripped = strip_entries_under(alias.as_os_str(), &[root]).expect("strip");
    assert!(stripped.is_empty(), "{stripped:?}");
}

#[test]
fn variables_naming_a_program_in_the_callers_root_are_recognized() {
    let base = kernal_api::fs::TemporaryDirectory::new().expect("tmp");
    let root = base.path().join(".soldr");
    let shims = root.join("bin").join("linker-shims").join("v1");
    std::fs::create_dir_all(&shims).expect("shims");
    let linker = shims.join("clang-afe5f3c59276da8fcce9");
    std::fs::write(&linker, b"").expect("linker shim");
    let elsewhere = base.path().join("usr-bin");
    std::fs::create_dir_all(&elsewhere).expect("bin");
    std::fs::write(elsewhere.join("clang"), b"").expect("clang");
    let path = std::env::join_paths([shims.as_path(), elsewhere.as_path()]).expect("join");
    let roots = [root.clone()];
    let names = |value: &str| names_program_under(OsStr::new(value), &path, &roots);
    // A bare linker-shim name found through PATH, and an absolute shim path
    // followed by its real compiler (the `CC` shape).
    assert!(names("clang-afe5f3c59276da8fcce9"));
    let cc = format!(
        "{} /usr/bin/cc",
        root.join("v0.9.49/shims/zccache-soldr").display()
    );
    assert!(names(&cc));
    // A user's own settings and plain values are not touched.
    assert!(!names("clang"));
    assert!(!names("/usr/bin/cc"));
    assert!(!names("1"));
    assert!(!names("soldr-managed"));
}

#[test]
fn env_inspection_fast_path_skips_plain_metadata_and_keeps_tools_and_paths() {
    let inspect = |key: &str, value: &str| should_inspect_env(OsStr::new(key), OsStr::new(value));
    // Metadata vars without path separators skip PATH lookups completely.
    assert!(!inspect("GITHUB_ACTIONS", "true"));
    assert!(!inspect("CARGO_PKG_NAME", "soldr-cli"));
    assert!(!inspect("RUNNER_OS", "Linux"));
    assert!(!inspect("NEXTEST_TEST_NAME", "unit::fast"));
    assert!(!inspect("PATH", "/usr/bin:/bin"));
    assert!(!inspect("RUSTUP_HOME", "/home/user/.soldr/rustup"));
    assert!(!inspect("CARGO_HOME", "/home/user/.soldr/cargo"));

    // Tool override keys are inspected even for bare binary names.
    assert!(inspect("CC", "clang-afe5f3c59276da8fcce9"));
    assert!(inspect("CXX", "clang++"));
    assert!(inspect("AR", "llvm-ar"));
    assert!(inspect(
        "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER",
        "clang-afe5f3c59276da8fcce9"
    ));
    assert!(inspect("RUSTC_WRAPPER", "sccache"));
    assert!(inspect("CARGO", "cargo"));

    // Other keys whose values contain path separators are still inspected.
    assert!(inspect("CUSTOM_TOOL", "/home/user/.soldr/bin/tool"));
    assert!(inspect("WIN_TOOL", r"C:\soldr\bin\tool.exe"));
}
