use super::{apply_to_process_target_scoped_in, BlessedPrep, SoldrError};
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
pub(crate) fn supports_clippy_batch_target(target: &str) -> bool {
    TargetTriple::from_triple(target).is_ok_and(supports_clippy_batch_target_triple)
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
                batch_plan.set(key.clone(), value.render_for(key));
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
    apply_to_process_target_scoped_in(&batch, workspace_dir)?;
    Ok(crate::cli_dispatch::insert_cargo_config_args(
        args,
        &batch.cargo_args,
    ))
}
