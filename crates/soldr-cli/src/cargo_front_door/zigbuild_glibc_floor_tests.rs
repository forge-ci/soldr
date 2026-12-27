//! Unit tests for cargo-zigbuild `.major.minor` glibc floor targets (soldr#5485).

use super::*;
use crate::TEST_PROCESS_ENV_LOCK as ENV_LOCK;

type EnvVarGuard = soldr_core::test_util::ScopedEnv;

fn remove_env_vars(keys: &[&'static str]) -> Vec<EnvVarGuard> {
    keys.iter()
        .map(|&key| {
            EnvVarGuard::remove(crate::core::EnvName::parse(key).expect("registered env name"))
        })
        .collect()
}

fn argvec(s: &str) -> Vec<String> {
    s.split_whitespace().map(str::to_string).collect()
}

#[test]
fn zigbuild_env_overrides_and_preflight_support_glibc_floor_targets() {
    let _lock = ENV_LOCK.lock();
    let cases: [(&str, &str, [&'static str; 5], bool); 2] = [
        (
            "aarch64-unknown-linux-gnu.2.17",
            "aarch64-linux-gnu.2.17",
            [
                "CC_aarch64_unknown_linux_gnu",
                "CXX_aarch64_unknown_linux_gnu",
                "AR_aarch64_unknown_linux_gnu",
                "RANLIB_aarch64_unknown_linux_gnu",
                "CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER",
            ],
            true,
        ),
        (
            "x86_64-unknown-linux-gnu.2.17",
            "x86_64-linux-gnu.2.17",
            [
                "CC_x86_64_unknown_linux_gnu",
                "CXX_x86_64_unknown_linux_gnu",
                "AR_x86_64_unknown_linux_gnu",
                "RANLIB_x86_64_unknown_linux_gnu",
                "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER",
            ],
            false,
        ),
    ];

    for (requested, zig_target, expected_keys, requires_preflight) in cases {
        let _guards = remove_env_vars(&expected_keys);

        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(dir.path().join("soldr"));
        let mut env = Vec::new();

        append_zigbuild_env_overrides(&paths, requested, &mut env).unwrap();

        let map: std::collections::HashMap<_, _> = env.iter().cloned().collect();
        for key in expected_keys {
            let value = map
                .get(key)
                .unwrap_or_else(|| panic!("missing {key} for {requested}; got {map:?}"));
            assert!(
                value.contains("zigbuild-shims") && value.contains(requested),
                "{key} should point at glibc-floor-scoped shim dir, got {value}"
            );
        }

        let cc_body = std::fs::read_to_string(map.get(expected_keys[0]).unwrap()).unwrap();
        assert!(
            cc_body.contains(&format!("-target {zig_target}")),
            "cc wrapper for {requested} must pass -target {zig_target}, got: {cc_body}"
        );

        let args = argvec(&format!("zigbuild --target {requested} --release"));
        let mut bare_cmd = std::process::Command::new("cargo");
        if requires_preflight {
            assert!(
                emit_zig_cross_linker_preflight(&bare_cmd, &args).is_err(),
                "preflight must reject missing linker for {requested}"
            );
        }
        for (key, value) in &env {
            crate::core::EnvName::from_plan(key)
                .unwrap()
                .set_on(&mut bare_cmd, value);
        }
        emit_zig_cross_linker_preflight(&bare_cmd, &args).unwrap_or_else(|err| {
            panic!(
                "preflight must succeed for {requested} once zigbuild overrides are applied: {err}"
            )
        });
    }
}
