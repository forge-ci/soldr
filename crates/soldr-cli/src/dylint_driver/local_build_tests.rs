use super::*;
use crate::core::EnvKey;
use std::ffi::OsStr;

fn fixture_tools(root: &Path) {
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    for tool in ["cargo", "rustc"] {
        std::fs::write(
            bin.join(format!("{tool}{}", std::env::consts::EXE_SUFFIX)),
            [],
        )
        .unwrap();
    }
}

#[test]
fn driver_command_ignores_stable_overrides() {
    let plan = DylintToolchainPlan::identity(
        "nightly-2026-08-15".into(),
        "nightly".into(),
        "fixture".into(),
    );
    let qualified = qualified_driver_channel(&plan).unwrap();
    let cwd = std::env::current_dir().unwrap();
    if cwd.join("driver-command-fixture").is_file() {
        check_driver_command(&cwd, &plan, &qualified);
        return;
    }

    // Re-enter this test in a child so the resolver sees real overrides
    // without changing process-global state in the test harness.
    for key in [EnvKey::RustupHome, EnvKey::SoldrRustupHome] {
        let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let root = temp.path();
        let home = root.join("rustup");
        let stable = root.join("stable");
        fixture_tools(&stable);
        if key == EnvKey::RustupHome {
            fixture_tools(&home.join("toolchains").join(&qualified));
        } else {
            let lower = root.join("lower");
            let source = lower.join("toolchains").join(&plan.channel);
            fixture_tools(&source);
            std::fs::write(source.join(crate::core::scope::LOWER_TOOLCHAIN_STAMP), []).unwrap();
            crate::core::scope::mount_lower_toolchains(root, &home, &lower).unwrap();
        }
        std::fs::write(root.join("driver-command-fixture"), []).unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .current_dir(root)
            .args([
                "--exact",
                "dylint_driver::local_build::tests::driver_command_ignores_stable_overrides",
                "--nocapture",
            ])
            .env_remove_key(EnvKey::SoldrScope)
            .env_remove_key(EnvKey::RustupHome)
            .env_remove_key(EnvKey::SoldrRustupHome)
            .env_key(key, &home)
            .env_key(EnvKey::RustupToolchain, "stable")
            .env_key(
                EnvKey::SoldrRealCargo,
                path_toolchain_binary(&stable, "cargo").unwrap(),
            )
            .env_key(
                EnvKey::SoldrRealRustc,
                path_toolchain_binary(&stable, "rustc").unwrap(),
            )
            .env_remove_key(EnvKey::SoldrTestCargoBin)
            .env_remove_key(EnvKey::SoldrTestRustcBin);
        let output =
            crate::core::command_output_with_timeout(&mut child, "driver command fixture").unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{output:?}"
        );
    }
}

fn check_driver_command(cwd: &Path, plan: &DylintToolchainPlan, qualified: &str) {
    let home = crate::dylint_rustup_home::dylint_rustup_home().unwrap();
    assert_eq!(
        home.canonicalize().unwrap(),
        cwd.join("rustup").canonicalize().unwrap()
    );
    let name = if cwd.join("lower").exists() {
        &plan.channel
    } else {
        qualified
    };
    let root = home.join("toolchains").join(name);
    let cargo = path_toolchain_binary(&root, "cargo").unwrap();
    let rustc = path_toolchain_binary(&root, "rustc").unwrap();
    let command = driver_build_command(&home, plan, qualified, cwd).unwrap();
    let env: std::collections::HashMap<_, _> = command.get_envs().collect();
    assert_eq!(
        (command.get_program(), env[OsStr::new(EnvKey::Rustc.name())]),
        (cargo.as_os_str(), Some(rustc.as_os_str()))
    );
    assert_eq!(
        env[OsStr::new(EnvKey::RustupHome.name())],
        Some(home.as_os_str())
    );
    assert_eq!(
        env[OsStr::new(EnvKey::RustupToolchain.name())],
        Some(OsStr::new(qualified))
    );
    if crate::platform::host::facts::os() != crate::platform::host::facts::HostOs::Windows {
        let rpath = format!("-Wl,-rpath,{}", root.join("lib").display());
        assert!([EnvKey::Rustflags, EnvKey::CargoEncodedRustflags]
            .iter()
            .any(|key| {
                env.get(OsStr::new(key.name()))
                    .copied()
                    .flatten()
                    .is_some_and(|flags| flags.to_string_lossy().contains(&rpath))
            }));
    }
    for (tool, key) in [
        ("cargo", EnvKey::SoldrRealCargo),
        ("rustc", EnvKey::SoldrRealRustc),
    ] {
        assert_eq!(env[OsStr::new(key.name())], None);
        assert_eq!(
            crate::resolve_toolchain_binary_for_channel(tool, Some(qualified))
                .unwrap()
                .as_os_str(),
            key.get_os().unwrap()
        );
    }
}
