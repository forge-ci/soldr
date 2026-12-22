//! Which Dylint target tree `soldr dylint cook` is preparing (soldr#3042
//! step 3).
//!
//! There are two Dylint target trees, and they must never share a cook
//! digest. `target/dylint/target` is the tree `cargo dylint` analyses the
//! workspace in (the historical, and until now only, `soldr dylint cook`
//! surface). `target/dylint/tests` is the dependency layer the Dylint
//! UI-test stages (`ci_test/plan.rs`'s `dylint-test-*` stages) compile
//! their `trybuild`/UI harnesses against. The two trees are populated by
//! differently-shaped cargo invocations (check vs. build — see
//! [`CookTree::operation`]), so collapsing them into one
//! digest would let one tree's cook satisfy the other's marker while leaving
//! the wrong-shaped artifacts on disk.

use crate::core::SoldrError;

/// Which of the two Dylint target trees a `soldr dylint cook` invocation is
/// preparing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum CookTree {
    /// `target/dylint/target` — the tree `cargo dylint` analyses the
    /// workspace in. Historical default; every existing `soldr dylint cook`
    /// behaviour is this variant.
    #[default]
    Analysis,
    /// `target/dylint/tests` — the dependency layer the Dylint UI-test
    /// stages compile their `trybuild`/UI harnesses against.
    Tests,
}

impl CookTree {
    /// Parse `--tree <value>`. Unknown values name both accepted spellings
    /// in the error so a typo is actionable without a docs round-trip.
    pub(crate) fn parse(value: &str) -> Result<Self, SoldrError> {
        match value {
            "analysis" => Ok(Self::Analysis),
            "tests" => Ok(Self::Tests),
            other => Err(SoldrError::Other(format!(
                "soldr dylint cook: unknown --tree `{other}`; expected `analysis` or `tests`"
            ))),
        }
    }

    /// The spelling that enters the cook digest (see `dylint_cook.rs`'s
    /// `build_output`) and the JSON `build_shape.tree` field. Kept distinct
    /// from [`Self::directory`] so a future third tree does not have to
    /// reuse a directory name as its digest identity.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Analysis => "analysis",
            Self::Tests => "tests",
        }
    }

    /// The `target/dylint/<directory>` path segment. `"target"` for
    /// [`Self::Analysis`] is the historical spelling and is preserved
    /// byte-for-byte — every existing analysis-tree path must not move.
    pub(crate) fn directory(self) -> &'static str {
        match self {
            Self::Analysis => "target",
            Self::Tests => "tests",
        }
    }

    /// The cargo operation this tree's cook is shaped as.
    ///
    /// FACT 2 (soldr#3042 step 3): `cargo check` emits `.rmeta` under a
    /// different fingerprint mode than the `cargo test` the UI-test stage
    /// runs (`ci_test/plan.rs:160-177`), so a check-shaped cook of the tests
    /// tree would be recompiled wholesale the first time the UI-test stage
    /// touched it. The tests tree must be build-shaped; the analysis tree
    /// keeps its historical check shape.
    pub(crate) fn operation(self) -> &'static str {
        match self {
            Self::Analysis => "check",
            Self::Tests => "build",
        }
    }

    /// The nightly-channel path segment cargo's `--target-dir` must resolve
    /// to, so the cook lands where its consumer looks.
    ///
    /// Both trees use the host-qualified toolchain from
    /// `ci_test::plan::canonical_channel`. That is the `RUSTUP_TOOLCHAIN`
    /// cargo-dylint names `dylint/target/<toolchain>` by, and the key
    /// `soldr ci-test` freezes for all three Dylint trees. The analysis tree
    /// used to take the truncated driver-identity key from
    /// `dylint_libraries::canonical_channel` instead, so its cook wrote
    /// `nightly-2026-05-28` while every consumer read
    /// `nightly-2026-05-28-<host>` (soldr#3049). That truncated key still names
    /// the published driver, which is keyed on the dated nightly alone; it just
    /// never names a target directory.
    pub(crate) fn channel_segment(self, channel: &str, host: &str) -> String {
        crate::ci_test::plan::canonical_channel(channel, host)
    }
}

/// Apply the exact `dylint-*` stage environment from `ci_test/execute.rs`
/// (`StageCommandFactory::spawn`) to the current process before
/// [`crate::cargo_front_door::run_cargo_front_door`] spawns cargo, so
/// `--tree tests` produces artifacts with matching fingerprints (soldr#3042).
///
/// Mirrors four entries and deliberately overrides inherited values (e.g.
/// `SOLDR_LINKER=mold` would change `RUSTFLAGS` and invalidate every cooked
/// unit):
/// * `bootstrap.bin_dirs` prepended to `PATH` (exposes `dylint-link` for
///   `-C linker=dylint-link`);
/// * `bootstrap.env` (`dylint` / `dylint-link` bootstrap env);
/// * `SOLDR_LINKER=default` (keeps `RUSTFLAGS` fingerprints identical);
/// * `SOLDR_NO_GC_TARGET=1` (prevents mid-cook sweeping of the cooked tree).
pub(crate) fn apply_dylint_ui_test_environment(
    bootstrap: &crate::cargo_front_door::SubcommandToolBootstrap,
) -> Result<(), SoldrError> {
    if !bootstrap.bin_dirs.is_empty() {
        let mut dirs = bootstrap.bin_dirs.clone();
        if let Some(existing) = crate::core::EnvKey::Path.get_os() {
            dirs.extend(std::env::split_paths(&existing));
        }
        let joined = std::env::join_paths(dirs).map_err(|error| {
            SoldrError::Other(format!(
                "soldr dylint cook: failed to build PATH for the tests-tree cook: {error}"
            ))
        })?;
        crate::core::EnvKey::Path.set_var(joined);
    }
    crate::target_lifecycle::apply_plan_env(&bootstrap.env)?;
    crate::core::EnvKey::SoldrLinker.set_var("default");
    crate::core::EnvKey::SoldrNoGcTarget.set_var("1");
    Ok(())
}

#[cfg(test)]
#[path = "dylint_cook_tree_tests.rs"]
mod tests;
