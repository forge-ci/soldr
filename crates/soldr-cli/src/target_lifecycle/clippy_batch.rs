use super::{apply_to_process_target_scoped_with_cargo_args, BlessedPrep, SoldrError};
use crate::core::{EnvFamily, TargetEnvPlan, TargetTriple};

/// Cargo subcommands that prepare every requested `--target` into one shared,
/// target-scoped environment. Dylint forwards each `--target` verbatim to a
/// single nested `cargo check`, so `"check"` must batch alongside `"clippy"`
/// and `"dylint"` (soldr#4779, soldr#5766); without this, Hop-2 `cargo check`
/// prepared only its first target and leaked its flags across the batch.
pub(crate) fn batches_multiple_targets(subcommand: Option<&str>) -> bool {
    matches!(subcommand, Some("clippy" | "dylint" | "check"))
}

/// Typed predicate for [`supports_clippy_batch_target`].
pub(crate) fn supports_clippy_batch_target_triple(target: TargetTriple) -> bool {
    target.is_linux_gnu() || target.is_linux_musl()
}

/// These catalogue bundles provide absolute compiler paths and target-specific
/// flags, so their tool directories need not be added to a shared PATH.
///
/// ADV-7-11: parse through [`TargetTriple::parse_ignoring_glibc_floor`] so
/// canonical glibc-floored triples (`*.2.17`) are accepted alongside base triples.
pub(crate) fn supports_clippy_batch_target(target: &str) -> bool {
    TargetTriple::parse_ignoring_glibc_floor(target).is_ok_and(supports_clippy_batch_target_triple)
}

pub(crate) fn scope_linux_bundle_env(env: &mut [(String, String)], target: TargetTriple) {
    for (key, _) in env {
        if let Some(scoped) = EnvFamily::linux_bundle_scoped(key, target.as_str()) {
            // cmake-rs gets its compiler and sysroot flags from the scoped
            // CC/CXX/CFLAGS/CXXFLAGS entries. Keep the bundle metadata scoped
            // as well so it cannot affect another target or a host build script.
            *key = scoped.name().to_owned();
        }
    }
}

#[cfg(test)]
pub(crate) fn apply_clippy_batch_prep(
    args: Vec<String>,
    preps: &[BlessedPrep],
) -> Result<Vec<String>, SoldrError> {
    apply_clippy_batch_prep_in(args, preps, None)
}

pub(crate) fn apply_clippy_batch_prep_in(
    args: Vec<String>,
    preps: &[BlessedPrep],
    workspace_dir: Option<&std::path::Path>,
) -> Result<Vec<String>, SoldrError> {
    let mut batch = BlessedPrep::default();
    let mut batch_plan = TargetEnvPlan::new();
    for prep in preps {
        let target_plan = TargetEnvPlan::from_raw_entries(&prep.env)?;
        for (key, value) in target_plan.iter() {
            if let Some(existing) = batch_plan.get(key) {
                if existing != value {
                    return Err(SoldrError::Other(format!(
                        "conflicting SDK environment for a batched multi-target lint: {}",
                        key.name()
                    )));
                }
            } else {
                // ADV-7-07: merge structured EnvPlanValue directly without
                // round-tripping through `to_whitespace_lossy()`.
                batch_plan.merge_entry(key.clone(), value);
            }
        }
        for dir in prep.path_prefix() {
            if !batch.path_dirs.contains(&dir) {
                batch.path_dirs.push(dir);
            }
        }
        batch.cargo_args.extend(prep.cargo_args.iter().cloned());
    }
    batch.env = batch_plan.to_pairs();
    let space_bearing_args =
        apply_to_process_target_scoped_with_cargo_args(&batch, workspace_dir)?;
    batch.cargo_args.extend(space_bearing_args);
    Ok(crate::cli_dispatch::insert_cargo_config_args(
        args,
        &batch.cargo_args,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::EnvKey;

    #[test]
    fn adv_7_11_supports_glibc_floored_batch_targets() {
        assert!(supports_clippy_batch_target(
            "x86_64-unknown-linux-gnu.2.17"
        ));
        assert!(supports_clippy_batch_target(
            "aarch64-unknown-linux-gnu.2.17"
        ));
        assert!(supports_clippy_batch_target("x86_64-unknown-linux-musl"));
        assert!(!supports_clippy_batch_target("x86_64-pc-windows-msvc"));
    }

    #[test]
    fn adv_7_07_and_08_batch_clears_ambient_globals_and_preserves_space_bearing_flags() {
        let _lock = crate::TEST_PROCESS_ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let gnu_key = EnvFamily::CargoTargetRustflags.target("x86_64-unknown-linux-gnu");
        let musl_key = EnvFamily::CargoTargetRustflags.target("aarch64-unknown-linux-musl");
        let _g1 = crate::EnvVarGuard::remove(&gnu_key);
        let _g2 = crate::EnvVarGuard::remove(&musl_key);
        let _g_rf = crate::EnvVarGuard::set(EnvKey::Rustflags, "-D warnings");
        let _g_enc = crate::EnvVarGuard::set(
            EnvKey::CargoEncodedRustflags,
            "--remap-path-prefix\u{1f}/my wt=/src",
        );

        let mut p1 = BlessedPrep::default();
        p1.env.push((
            gnu_key.name().to_string(),
            "-C link-arg=--sysroot=/gnu/sysroot".to_string(),
        ));
        let mut p2 = BlessedPrep::default();
        p2.env.push((
            musl_key.name().to_string(),
            "-C link-arg=--sysroot=/musl/sysroot".to_string(),
        ));

        let out_args = apply_clippy_batch_prep_in(
            vec!["clippy".into(), "--workspace".into()],
            &[p1, p2],
            None,
        )
        .expect("batch prep");
        assert!(EnvKey::Rustflags.get_os().is_none());
        assert!(EnvKey::CargoEncodedRustflags.get_os().is_none());
        assert!(
            out_args.iter().any(|a| {
                a.starts_with("target.x86_64-unknown-linux-gnu.rustflags=[")
                    && a.contains("/my wt=/src")
                    && a.contains("--sysroot=/gnu/sysroot")
            }),
            "space-bearing GNU batch flags missing: {out_args:?}"
        );
        assert!(
            out_args.iter().any(|a| {
                a.starts_with("target.aarch64-unknown-linux-musl.rustflags=[")
                    && a.contains("/my wt=/src")
                    && a.contains("--sysroot=/musl/sysroot")
            }),
            "space-bearing musl batch flags missing: {out_args:?}"
        );
    }
}
