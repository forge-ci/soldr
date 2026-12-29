//! forge-ci/soldr#5753 (#5770): prevent regression of raw `CARGO_TARGET_*`
//! string formatting and raw `\x1f` splicing in modules migrated to
//! `RustFlags` / `TargetEnvPlan` / `EnvFamily`.

use crate::common;

#[test]
fn migrated_files_ban_raw_cargo_target_formatting_and_raw_0x1f_splicing() {
    let workspace_root = common::workspace_root();
    let migrated_files = [
        "crates/soldr-cli/src/target_lifecycle.rs",
        "crates/soldr-cli/src/target_lifecycle/clippy_batch.rs",
        "crates/soldr-cli/src/blessed_build.rs",
        "crates/soldr-cli/src/blessed_build/lzma_override.rs",
        "crates/soldr-cli/src/blessed_build/openssl_override.rs",
        "crates/soldr-cli/src/blessed_build_crt.rs",
        "crates/soldr-cli/src/cargo_front_door/zthreads_fallback.rs",
        "crates/soldr-cli-build/src/native_cc.rs",
    ];
    let forbidden_patterns = [
        "\"CARGO_TARGET_",
        "\\x1f",
        "\\u{1f}",
        "format!(\"CC_",
        "format!(\"CXX_",
        "format!(\"AR_",
        "format!(\"RANLIB_",
        "format!(\"CFLAGS_",
        "format!(\"CXXFLAGS_",
        "format!(\"PKG_CONFIG_PATH_",
    ];

    let mut violations = Vec::new();
    for rel in migrated_files {
        let content = std::fs::read_to_string(workspace_root.join(rel))
            .unwrap_or_else(|err| panic!("failed to read {rel}: {err}"));
        // Strip inline `#[cfg(test)] mod tests { ... }` suffix when present.
        let production = content.split("\n#[cfg(test)]\n").next().unwrap_or(&content);
        for (line_no, line) in production.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.starts_with("//") {
                continue;
            }
            for pattern in forbidden_patterns {
                if line.contains(pattern) {
                    violations.push(format!(
                        "{rel}:{}: forbidden `{pattern}` in `{trimmed}`",
                        line_no + 1
                    ));
                }
            }
        }
    }
    assert!(
        violations.is_empty(),
        "migrated files must use RustFlags / TargetEnvPlan / EnvFamily instead of raw string formatting or \\x1f splicing:\n{}",
        violations.join("\n")
    );
}
