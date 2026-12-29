//! forge-ci/soldr#5753 (Item #1b): prevent regression of ad-hoc Cargo argv
//! flag parsing in modules migrated to `soldr_core::cargo_args::CargoInvocation`.

use std::fs;

use crate::common;

/// Production source files whose Cargo flag parsing has been consolidated onto
/// `soldr_core::cargo_args::CargoInvocation` and its span-indexed rewriters.
const MIGRATED_CARGO_ARG_FILES: &[&str] = &[
    "crates/soldr-core/src/core/tools/cargo/mod.rs",
    "crates/soldr-core/src/core/cargo_target_dir.rs",
    "crates/soldr-cli/src/pyo3_detect.rs",
    "crates/soldr-cli/src/target_alias.rs",
    "crates/soldr-cli/src/verdict/crates.rs",
    "crates/soldr-cli/src/lint_invocation.rs",
    "crates/soldr-cli/src/lint_cmd.rs",
    "crates/soldr-cli/src/fetch_overlap.rs",
    "crates/soldr-cli-diagnostics/src/build_log.rs",
    "crates/soldr-cli-remote/src/attestation_v2.rs",
    "crates/soldr-cli/src/cargo_front_door/canonical.rs",
    "crates/soldr-cli/src/cargo_front_door/config_args.rs",
    "crates/soldr-cli/src/cargo_front_door/fresh_units.rs",
    "crates/soldr-cli/src/cargo_front_door/disk.rs",
    "crates/soldr-cli/src/cargo_front_door/nested_cargo.rs",
    "crates/soldr-cli/src/cargo_front_door/no_cache_detach.rs",
    "crates/soldr-cli/src/cargo_front_door/subcommand.rs",
];

const BANNED_CARGO_FLAG_PATTERNS: &[&str] = &[
    "strip_prefix(\"--target=\")",
    "starts_with(\"--target=\")",
    "strip_prefix(\"--manifest-path=\")",
    "starts_with(\"--manifest-path=\")",
    "strip_prefix(\"--target-dir=\")",
    "starts_with(\"--target-dir=\")",
    "strip_prefix(\"--config=\")",
    "starts_with(\"--config=\")",
    "strip_prefix(\"--features=\")",
    "starts_with(\"--features=\")",
    "strip_prefix(\"--message-format=\")",
    "starts_with(\"--message-format=\")",
    "strip_prefix(\"--package=\")",
    "starts_with(\"--package=\")",
    "strip_prefix(\"--exclude=\")",
    "starts_with(\"--exclude=\")",
    "strip_prefix(\"--profile=\")",
    "starts_with(\"--profile=\")",
];

fn production_code_only(source: &str) -> &str {
    source
        .find("\n#[cfg(test)]")
        .map_or(source, |idx| &source[..idx])
}

#[test]
fn migrated_modules_do_not_hand_parse_cargo_flags() {
    let root = common::workspace_root();
    if !root.join("crates/soldr-core/src/cargo_args.rs").is_file() {
        eprintln!("cargo_args_parser_guard: skipping — checkout root absent");
        return;
    }
    let mut violations = Vec::new();
    for rel in MIGRATED_CARGO_ARG_FILES {
        let path = root.join(rel);
        let text = fs::read_to_string(&path)
            .unwrap_or_else(|err| panic!("failed to read {}: {err}", path.display()));
        let prod = production_code_only(&text);
        for (line_idx, line) in prod.lines().enumerate() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("//") {
                continue;
            }
            for pattern in BANNED_CARGO_FLAG_PATTERNS {
                if trimmed.contains(pattern) {
                    violations.push(format!("  {rel}:{}: matches `{pattern}`", line_idx + 1));
                }
            }
        }
    }
    assert!(
        violations.is_empty(),
        "soldr#5753: ad-hoc Cargo flag parsing regressed in migrated modules; \
         use `soldr_core::cargo_args::CargoInvocation` or its span-indexed rewriters:\n{}",
        violations.join("\n")
    );
}

#[test]
fn cook_args_never_uses_trim_start_matches_for_flag_prefixes() {
    let root = common::workspace_root();
    let cook_path = root.join("crates/soldr-cli/src/cook.rs");
    if !cook_path.is_file() {
        eprintln!("cargo_args_parser_guard: skipping — cook.rs absent");
        return;
    }
    let text = fs::read_to_string(&cook_path).expect("read cook.rs");
    let prod = production_code_only(&text);
    let mut violations = Vec::new();
    for (line_idx, line) in prod.lines().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("//") {
            continue;
        }
        if trimmed.contains("trim_start_matches(\"--") {
            violations.push(format!(
                "  crates/soldr-cli/src/cook.rs:{}: use `strip_prefix` instead of `trim_start_matches`",
                line_idx + 1
            ));
        }
    }
    assert!(
        violations.is_empty(),
        "soldr#5753: `trim_start_matches` strips repeated flag prefixes:\n{}",
        violations.join("\n")
    );
}
