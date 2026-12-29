use super::*;
use crate::{EnvVarGuard, TEST_PROCESS_ENV_LOCK};

fn files_under(root: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                found.push(path);
            }
        }
    }
    found.sort();
    found
}

/// A fake LLVM `bin` dir. `SOLDR_LLVM_DIR` makes `ensure_llvm_toolchain`
/// return it without any network, which is the stub fetcher: a real fetch
/// would have to leave files under the soldr root, and the tests assert none
/// appear.
fn fake_llvm_bin() -> kernal_api::fs::TemporaryDirectory {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("llvm dir");
    let clang = dir
        .path()
        .join(format!("clang{}", std::env::consts::EXE_SUFFIX));
    std::fs::write(&clang, "#!/bin/sh\nexit 0\n").expect("write clang");
    crate::platform::fs::permissions::make_executable(&clang).expect("chmod");
    dir
}

/// A fake `reld` executable. `SOLDR_RELD_BIN` makes `ensure_reld` return it
/// without downloading a release archive from GitHub over the network while
/// holding `TEST_PROCESS_ENV_LOCK`.
fn fake_reld_bin() -> (kernal_api::fs::TemporaryDirectory, std::path::PathBuf) {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("reld dir");
    let reld = dir
        .path()
        .join(format!("reld{}", std::env::consts::EXE_SUFFIX));
    std::fs::write(&reld, "#!/bin/sh\nexit 0\n").expect("write reld");
    crate::platform::fs::permissions::make_executable(&reld).expect("chmod");
    (dir, reld)
}

/// Remove the per-target linker/rustflags variables an outer `soldr cargo`
/// (CI, bosn) exports to the test process: the front door leaves an existing
/// non-empty value alone, which would hide the injection under test.
fn scrub_target_env() -> Vec<soldr_core::test_util::ScopedEnv> {
    use crate::core::{EnvFamily, EnvName};
    crate::core::snapshot_vars_os()
        .filter_map(|(key, _)| EnvName::parse(key.to_str()?))
        .filter(|key| {
            matches!(key, EnvName::Target(target) if matches!(target.family(),
            EnvFamily::CargoTargetLinker | EnvFamily::CargoTargetRustflags))
        })
        .map(soldr_core::test_util::ScopedEnv::remove)
        .collect()
}

fn runtime() -> kernal_api::rt::tokio::runtime::Runtime {
    kernal_api::rt::tokio::runtime::Runtime::new().expect("runtime")
}

#[test]
fn provisioning_uses_exactly_build_release_args() {
    // Both front-door gates depend on args; empty args silently skip cmake.
    assert_eq!(provisioning_args(), vec!["build", "--release"]);
    assert!(host_tooling::should_inject_native_cmake(
        &provisioning_args()
    ));
}

#[test]
fn prepare_then_front_door_agree_and_the_build_adds_nothing() {
    let _env = TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let llvm = fake_llvm_bin();
    let _llvm = EnvVarGuard::set(crate::core::EnvKey::SoldrLlvmDir, llvm.path());
    let (_reld_dir, reld_bin) = fake_reld_bin();
    let _reld = EnvVarGuard::set(crate::core::EnvKey::SoldrReldBin, &reld_bin);
    let _cmake = EnvVarGuard::set(crate::core::EnvKey::SoldrUseSystemCmake, "1");
    let _linker = EnvVarGuard::remove(crate::core::EnvKey::SoldrLinker);
    let _build_target = EnvVarGuard::remove(crate::core::EnvKey::CargoBuildTarget);
    // Force the managed-LLVM path even where rustc's bundled lld would apply.
    let _flags = EnvVarGuard::set(
        crate::core::EnvKey::Rustflags,
        "-Clink-self-contained=-linker",
    );
    let _scrub = scrub_target_env();

    let root = kernal_api::fs::TemporaryDirectory::new().expect("root");
    let paths = SoldrPaths::with_root(root.path().to_path_buf());

    let summary = runtime()
        .block_on(provision_native_build_tools(&paths))
        .expect("provision");
    let after_prepare = files_under(root.path());

    // The front door, with the same env, resolves the same linker...
    let mut command = std::process::Command::new("cargo");
    target::apply_linker_override_blocking(&mut command, &provisioning_args(), None, &paths)
        .expect("front door");
    let injected = command.get_envs().find_map(|(key, value)| {
        key.to_string_lossy()
            .ends_with("_LINKER")
            .then(|| value.map(|v| v.to_string_lossy().into_owned()))
            .flatten()
    });
    // The front door may name the shim relative to PATH (`linker_value_for_command`);
    // the content-addressed file name is the identity both must agree on.
    let shim_name = |value: Option<String>| {
        value.map(|value| {
            std::path::Path::new(&value)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or(value)
        })
    };
    let prepared = summary
        .linker
        .as_ref()
        .and_then(|linker| linker.driver.clone());
    assert_eq!(
        shim_name(prepared),
        shim_name(injected),
        "prepare and build disagree"
    );
    // ...and adds nothing under the root: no second fetch, no new shim.
    assert_eq!(files_under(root.path()), after_prepare);

    // Idempotent: a second prepare changes nothing either.
    let again = runtime()
        .block_on(provision_native_build_tools(&paths))
        .expect("second provision");
    assert_eq!(again, summary);
    assert_eq!(files_under(root.path()), after_prepare);
}

#[test]
fn nothing_provisioned_is_reported_explicitly() {
    let _env = TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _cmake = EnvVarGuard::set(crate::core::EnvKey::SoldrUseSystemCmake, "1");
    let _linker = EnvVarGuard::set(crate::core::EnvKey::SoldrLinker, "default");
    let _build_target = EnvVarGuard::remove(crate::core::EnvKey::CargoBuildTarget);

    let root = kernal_api::fs::TemporaryDirectory::new().expect("root");
    let paths = SoldrPaths::with_root(root.path().to_path_buf());
    let summary = runtime()
        .block_on(provision_native_build_tools(&paths))
        .expect("provision");

    assert!(!summary.provisioned);
    assert!(summary.linker.is_none() && !summary.cmake);
    let note = summary.note.as_deref().expect("a reason is given");
    assert!(
        note.contains("linker:") && note.contains("cmake:"),
        "{note}"
    );
    assert!(
        summary.render().starts_with("soldr: nothing provisioned ("),
        "{}",
        summary.render()
    );
    assert!(files_under(root.path()).is_empty(), "nothing was fetched");
}

#[test]
fn render_names_what_was_provisioned() {
    let summary = BuildToolsSummary {
        provisioned: true,
        linker: Some(BuildToolsLinker {
            choice: "fast".to_string(),
            target: "x86_64-unknown-linux-gnu".to_string(),
            driver: Some("/root/shim".to_string()),
            rustflags: None,
            reld: None,
        }),
        cmake: true,
        cross: None,
        note: None,
    };
    let line = summary.render();
    assert!(line.contains("linker fast for x86_64-unknown-linux-gnu -> /root/shim"));
    assert!(line.contains("managed cmake/ninja"));
}
