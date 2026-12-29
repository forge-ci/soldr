//! Unit tests for `lint_attest_scope` (LINT-09 / soldr#5767, ADV5-11 / #5832).

use super::*;

fn fixture_workspace() -> kernal_api::fs::TemporaryDirectory {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    fs::create_dir_all(dir.path().join("crates/soldr-cli/src")).unwrap();
    fs::write(
        dir.path().join("crates/soldr-cli/Cargo.toml"),
        "[package]\nname = \"soldr-cli\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::create_dir_all(dir.path().join("crates/soldr-platform/src")).unwrap();
    fs::write(
        dir.path().join("crates/soldr-platform/Cargo.toml"),
        "[package]\nname = \"soldr-platform\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    dir
}

/// ADV5-11: cross-target Dylint skip rules must stay aligned with
/// `ci/cross_dylint.py` and `local-gate.toml` `[gate.lanes.rust].keep`,
/// honor `SOLDR_PUSH_RUST_LINT_FULL=1`, require a `VerifiedBase`, and
/// classify `crates/*/build/**`, custom `package.build`, and
/// target-conditional `#[cfg(...)]` files as target-sensitive.
#[test]
fn lint_09_gate_and_policy_only_changes_skip_cross_dylint() {
    let dir = fixture_workspace();
    let rules = RustLaneRules::parse(include_str!("../../../local-gate.toml"));

    // `ci.toml` is a policy-only pin file (`NON_COMPILE_ROOT_FILES` in
    // `ci/cross_dylint.py`): never hits `rust/all/unchanged`, skips cross-dylint.
    assert!(
        is_rust_input("ci.toml", rules.as_ref()),
        "ci.toml must still require the Rust lane (never rust/all/unchanged)"
    );
    let ci_toml_reason =
        cross_dylint_skip_reason(dir.path(), &["ci.toml".to_owned()], rules.as_ref());
    assert!(
        ci_toml_reason
            .as_deref()
            .is_some_and(|msg| msg.starts_with("cross dylint: SKIPPED")),
        "ci.toml must skip cross-target Dylint, got {ci_toml_reason:?}"
    );

    // `local-gate.toml` `[gate.lanes.rust].keep` entries and files NOT in
    // `ci/cross_dylint.py` non-compile exclusions must NOT skip cross-Dylint.
    for must_not_skip in [
        "ci/local_gate.py",
        "ci/push_rust_lint.py",
        "local-gate.toml",
        "deny.toml",
        "ci-attestations.yml",
        "contracts/soldr-cli-json.v1.json",
        "Cargo.toml",
        "Cargo.lock",
        "rust-toolchain.toml",
        "crates/soldr-platform/src/lib.rs",
        "dylints/soldr_dylints/src/lib.rs",
        "src/soldr/_env.py",
    ] {
        assert_eq!(
            cross_dylint_skip_reason(dir.path(), &[must_not_skip.to_owned()], rules.as_ref()),
            None,
            "input `{must_not_skip}` must NOT skip cross-target Dylint (ADV5-11)"
        );
    }

    // Combining `ci.toml` with a platform-neutral crate edit still skips cross-target Dylint.
    let mixed = cross_dylint_skip_reason(
        dir.path(),
        &["ci.toml".into(), "crates/soldr-cli/src/lib.rs".into()],
        rules.as_ref(),
    );
    assert!(
        mixed
            .as_deref()
            .is_some_and(|msg| msg.contains("soldr-cli")),
        "mixed ci.toml + non-platform crate must skip cross-target Dylint, got {mixed:?}"
    );
}

/// ADV5-11 RED -> GREEN: `SOLDR_PUSH_RUST_LINT_FULL=1` (`full_sweep`) and
/// missing `verified_base` MUST NEVER skip cross-target Dylint, and
/// target-sensitive paths (`crates/*/build/**`, custom `[package].build`,
/// and `.rs` files with `#[cfg(target_os = ...)]` / `#[cfg(windows)]`)
/// MUST block cross-target Dylint skipping.
#[test]
fn adv5_11_full_sweep_missing_base_and_target_sensitive_inputs_block_cross_dylint_skip() {
    let dir = fixture_workspace();
    let rules = RustLaneRules::parse(include_str!("../../../local-gate.toml"));
    let verified = VerifiedBase {
        base_sha: "a".repeat(40),
        trust: BaseTrust::CryptographicTrailers,
    };
    let neutral_change = vec!["crates/soldr-cli/src/lib.rs".to_owned()];

    // 1. Incremental + VerifiedBase -> skips cross-Dylint.
    let ok = decide_rust_plan_from_inputs(
        dir.path(),
        &neutral_change,
        rules.as_ref(),
        Some(verified.clone()),
        &AttestPlanEnvConfig::default(),
    );
    assert!(matches!(
        ok,
        RustPlanDecision::Compile {
            cross_dylint_skip_reason: Some(_),
            ..
        }
    ));

    // 2. `SOLDR_PUSH_RUST_LINT_FULL=1` (`full_sweep: true`) -> NEVER skips!
    let full = decide_rust_plan_from_inputs(
        dir.path(),
        &neutral_change,
        rules.as_ref(),
        Some(verified.clone()),
        &AttestPlanEnvConfig {
            full_sweep: true,
            ..Default::default()
        },
    );
    assert!(
        matches!(
            full,
            RustPlanDecision::Compile {
                cross_dylint_skip_reason: None,
                ..
            }
        ),
        "ADV5-11: SOLDR_PUSH_RUST_LINT_FULL=1 must never skip cross-target Dylint, got {full:?}"
    );

    // 3. Missing `verified_base` -> NEVER skips (even on `ci.toml` or neutral crate)!
    for changes in [neutral_change, vec!["ci.toml".to_owned()]] {
        let unverified = decide_rust_plan_from_inputs(
            dir.path(),
            &changes,
            rules.as_ref(),
            None,
            &AttestPlanEnvConfig::default(),
        );
        assert!(
            matches!(
                unverified,
                RustPlanDecision::Compile {
                    cross_dylint_skip_reason: None,
                    ..
                }
            ),
            "ADV5-11: unverified base must fail closed for {changes:?}, got {unverified:?}"
        );
    }

    // 4. `crates/<crate>/build/*.rs` blocks cross-Dylint skip.
    assert_eq!(
        CrossDylintSkipProof::try_prove(
            dir.path(),
            &["crates/soldr-cli/build/gen.rs".to_owned()],
            rules.as_ref(),
            &verified,
            SweepMode::Incremental,
        ),
        None
    );

    // 5. Custom `[package].build = "custom_build.rs"` blocks cross-Dylint skip.
    fs::write(
        dir.path().join("crates/soldr-cli/Cargo.toml"),
        "[package]\nname = \"soldr-cli\"\nversion = \"0.1.0\"\nbuild = \"custom_build.rs\"\n",
    )
    .unwrap();
    assert_eq!(
        CrossDylintSkipProof::try_prove(
            dir.path(),
            &["crates/soldr-cli/custom_build.rs".to_owned()],
            rules.as_ref(),
            &verified,
            SweepMode::Incremental,
        ),
        None
    );

    // 6. `.rs` file with `#[cfg(target_os = "windows")]` blocks cross-Dylint skip.
    fs::write(
        dir.path().join("crates/soldr-cli/src/target_cond.rs"),
        "#[cfg(target_os = \"windows\")]\npub fn win_only() {}\n",
    )
    .unwrap();
    assert_eq!(
        CrossDylintSkipProof::try_prove(
            dir.path(),
            &["crates/soldr-cli/src/target_cond.rs".to_owned()],
            rules.as_ref(),
            &verified,
            SweepMode::Incremental,
        ),
        None
    );
}
