use super::*;

fn argv(text: &str) -> Vec<String> {
    text.split_whitespace().map(str::to_owned).collect()
}

fn folded(clippy: &str, dylint: &str) -> Option<String> {
    fold_argv(&argv(clippy), &argv(dylint)).map(|args| args.join(" "))
}

#[test]
fn a_pair_over_the_same_targets_becomes_one_pass() {
    assert_eq!(
        folded(
            "clippy --workspace --all-targets -- -D warnings",
            "dylint --all -- --workspace --lib --bins",
        )
        .as_deref(),
        Some("dylint --with-clippy=lib,bins --all -- --workspace --all-targets"),
    );
    assert_eq!(
        folded(
            "clippy -p a --lib --target t -- -D warnings",
            "dylint --all -- -p a --lib --target t",
        )
        .as_deref(),
        Some("dylint --with-clippy --all -- -p a --lib --target t"),
    );
    // The same flags in another order.
    assert_eq!(
        folded(
            "clippy --all-targets --target t --workspace -- -D warnings",
            "dylint --all -- --workspace --lib --bins --target t",
        )
        .as_deref(),
        Some("dylint --with-clippy=lib,bins --all -- --all-targets --target t --workspace"),
    );
}

#[test]
fn passes_that_check_different_things_stay_apart() {
    for (clippy, dylint) in [
        // Dylint checks targets Clippy does not.
        (
            "clippy --workspace --lib -- -D warnings",
            "dylint --all -- --workspace --all-targets",
        ),
        // Different packages, platforms and features.
        (
            "clippy -p a --lib -- -D warnings",
            "dylint --all -- --workspace --lib",
        ),
        (
            "clippy --workspace --lib --target a -- -D warnings",
            "dylint --all -- --workspace --lib --target b",
        ),
        (
            "clippy --workspace --lib --all-features -- -D warnings",
            "dylint --all -- --workspace --lib",
        ),
        (
            "clippy -p a --lib --target b -- -D warnings",
            "dylint --all -- -p b --lib --target a",
        ),
        // A warning policy the combined pass does not reproduce.
        (
            "clippy --workspace --lib -- -W clippy::pedantic",
            "dylint --all -- --workspace --lib",
        ),
    ] {
        assert_eq!(folded(clippy, dylint), None, "{clippy} / {dylint}");
    }
}

#[test]
fn only_matching_steps_fold_and_the_rest_keep_their_order() {
    let step = |label: &str, args: &str| PlannedStep::Cargo {
        label: label.to_owned(),
        args: argv(args),
    };
    let steps = fold_lint_steps(vec![
        step("fmt", "fmt --all -- --check"),
        step("dylint", "dylint --all -- --workspace --lib"),
        step(
            "clippy --target t",
            "clippy --workspace --lib --target t -- -D warnings",
        ),
        step("clippy", "clippy --workspace --all-targets -- -D warnings"),
    ]);
    let labels: Vec<_> = steps.iter().map(PlannedStep::label).collect();
    assert_eq!(labels, ["fmt", "clippy+dylint", "clippy --target t"]);
}

#[test]
fn the_flag_is_private_to_soldr() {
    let (kept, scope) =
        strip_flag(&argv("dylint --with-clippy=lib,bins --all -- --workspace")).unwrap();
    assert_eq!(kept, argv("dylint --all -- --workspace"));
    assert_eq!(
        scope,
        Some(LibraryScope::Only(vec![
            DylintTarget::Lib,
            DylintTarget::Bins
        ]))
    );
    let (_, scope) = strip_flag(&argv("dylint --with-clippy --all")).unwrap();
    assert_eq!(scope, Some(LibraryScope::Everything));

    let passed_through = argv("dylint --all -- --with-clippy");
    assert_eq!(strip_flag(&passed_through).unwrap(), (passed_through, None));
    assert!(strip_flag(&argv("dylint --with-clippy=nope --all")).is_err());
    assert!(strip_flag(&argv("clippy --with-clippy")).is_err());
}

const CHANNEL: &str = "nightly-2026-11-13";

fn put_driver(drivers: &Path, name: &str, program: &str) {
    let dir = drivers.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("dylint-driver"), "#!/bin/sh").unwrap();
    std::fs::write(dir.join("dylint-driver-real"), program).unwrap();
}

#[test]
fn a_driver_without_clippy_is_refused_instead_of_skipping_it() {
    let mut command = std::process::Command::new("unused");
    let old = DylintDriverVersion::new(6, 6, 0);
    assert!(apply_to_command(&mut command, &LibraryScope::Everything, old).is_err());
    assert_eq!(command.get_envs().count(), 0);

    let drivers = kernal_api::fs::TemporaryDirectory::new().unwrap();
    put_driver(drivers.path(), CHANNEL, "DYLINT_SOLDR_CLIPPY");
    command.env_key(EnvKey::DylintDriverPath, drivers.path());
    command.env_key(EnvKey::SoldrDylintToolchain, CHANNEL);
    let _width = crate::EnvVarGuard::set(EnvKey::ZccacheFrontendJobs, "3");
    command.env_key(EnvKey::ZccacheFrontendJobs, "1");
    let scope = LibraryScope::Only(vec![DylintTarget::Lib]);
    apply_to_command(&mut command, &scope, FIRST_DRIVER_WITH_CLIPPY).unwrap();
    let value = |key| crate::toolchain_dir_name::effective_command_env(&command, key);
    assert_eq!(value(EnvKey::DylintSoldrClippy), Some("1".into()));
    assert_eq!(value(EnvKey::ZccacheFrontendJobs), Some("3".into()));
    assert_eq!(value(EnvKey::DylintSoldrLibraryTargets), Some("lib".into()));
    assert!(value(EnvKey::DylintRustflags)
        .is_some_and(|flags| flags.to_string_lossy().ends_with("-D warnings")));
}

#[test]
fn a_driver_that_ignores_the_switch_is_not_trusted() {
    let drivers = kernal_api::fs::TemporaryDirectory::new().unwrap();
    assert!(!has_clippy_driver(drivers.path(), CHANNEL), "none present");

    let host = "nightly-2026-11-13-host";
    put_driver(drivers.path(), host, "..DYLINT_SOLDR_CLIPPY..");
    put_driver(
        drivers.path(),
        "nightly-2026-01-01-host",
        "another toolchain's driver",
    );
    assert!(has_clippy_driver(drivers.path(), CHANNEL));

    put_driver(drivers.path(), host, "an upstream build");
    assert!(!has_clippy_driver(drivers.path(), CHANNEL));
}

/// What `soldr lint` picks for a repository on `workspace` whose lint library
/// pins `library`, with `option` in its lint table.
fn picked(option: &str, workspace: &str, library: &str) -> ClippyPass {
    let _lock = crate::TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _clean = [
        EnvKey::RustupToolchain,
        EnvKey::SoldrDylintToolchain,
        EnvKey::SoldrDylintConfiguredToolchain,
        EnvKey::SoldrLintSeparateClippy,
    ]
    .map(crate::EnvVarGuard::remove);
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let pin = |channel: &str| format!("[toolchain]\nchannel = \"{channel}\"\n");
    let library_dir = dir.path().join("dylints/rules");
    std::fs::create_dir_all(&library_dir).unwrap();
    std::fs::write(
        dir.path().join("Cargo.toml"),
        format!(
            "[workspace]\nmembers = []\n\
             [workspace.metadata.dylint]\nlibraries = [{{ path = \"dylints/rules\" }}]\n\
             [workspace.metadata.soldr.lint]\n{option}\n"
        ),
    )
    .unwrap();
    std::fs::write(dir.path().join("rust-toolchain.toml"), pin(workspace)).unwrap();
    std::fs::write(library_dir.join("rust-toolchain.toml"), pin(library)).unwrap();
    let (config, _) = crate::cargo_metadata_soldr::lint_config_from(dir.path()).unwrap();
    clippy_pass(&config, dir.path())
}

/// soldr#6015: Dylint exits 0 without compiling when it has no library, so a
/// combined pass there would report a Clippy pass that never ran.
#[test]
fn a_workspace_without_lint_libraries_keeps_its_clippy_pass() {
    let _lock = crate::TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _clean =
        [EnvKey::RustupToolchain, EnvKey::SoldrLintSeparateClippy].map(crate::EnvVarGuard::remove);
    let driver = crate::fetch::known_tools::DYLINT_DRIVER_NIGHTLY;
    for option in ["", "clippy_in_dylint = true"] {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            format!("[workspace]\nmembers = []\n[workspace.metadata.soldr.lint]\n{option}\n"),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("rust-toolchain.toml"),
            format!("[toolchain]\nchannel = \"{driver}\"\n"),
        )
        .unwrap();
        let (config, _) = crate::cargo_metadata_soldr::lint_config_from(dir.path()).unwrap();
        assert_eq!(
            clippy_pass(&config, dir.path()),
            ClippyPass::Separate,
            "{option:?}"
        );
    }
}

#[test]
fn one_pass_is_the_default_only_on_the_drivers_compiler() {
    use crate::fetch::known_tools::DYLINT_DRIVER_NIGHTLY as DRIVER;
    for (option, workspace, library, expected) in [
        ("", DRIVER, DRIVER, ClippyPass::InDylint),
        ("", "1.100.0", DRIVER, ClippyPass::Separate),
        ("", DRIVER, "nightly-2026-08-15", ClippyPass::Separate),
        (
            "clippy_in_dylint = false",
            DRIVER,
            DRIVER,
            ClippyPass::Separate,
        ),
        (
            "clippy_in_dylint = true",
            "1.100.0",
            DRIVER,
            ClippyPass::InDylint,
        ),
        (
            "steps = ['fmt', 'clippy']",
            DRIVER,
            DRIVER,
            ClippyPass::Separate,
        ),
    ] {
        assert_eq!(
            picked(option, workspace, library),
            expected,
            "{option:?} on {workspace} with {library}"
        );
    }
}
