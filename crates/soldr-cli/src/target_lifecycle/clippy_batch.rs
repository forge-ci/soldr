use super::{
    apply_to_process_target_scoped, flag_global_key, merge_flag_values, BlessedPrep, SoldrError,
};

/// Cargo subcommands that prepare every requested `--target` into one shared,
/// target-scoped environment. Dylint forwards each `--target` verbatim to a
/// single `cargo check`, so it batches exactly like Clippy (soldr#4779);
/// without this, a multi-target Dylint prepared only its first target.
pub(crate) fn batches_multiple_targets(subcommand: Option<&str>) -> bool {
    matches!(subcommand, Some("clippy" | "dylint"))
}

/// These catalogue bundles provide absolute compiler paths and target-specific
/// flags, so their tool directories need not be added to a shared PATH.
pub(crate) fn supports_clippy_batch_target(target: &str) -> bool {
    matches!(
        target,
        "x86_64-unknown-linux-gnu"
            | "aarch64-unknown-linux-gnu"
            | "x86_64-unknown-linux-musl"
            | "aarch64-unknown-linux-musl"
    )
}

pub(crate) fn scope_linux_bundle_env(env: &mut [(String, String)], target: &str) {
    let suffix = target.replace('-', "_");
    for (key, _) in env {
        if key == "PKG_CONFIG_LIBDIR"
            || key.starts_with("CMAKE_")
            || key.starts_with("SOLDR_GNU_LINUX_")
            || key.starts_with("SOLDR_MUSL_LINUX_")
        {
            // cmake-rs gets its compiler and sysroot flags from the scoped
            // CC/CXX/CFLAGS/CXXFLAGS entries. Keep the bundle metadata scoped
            // as well so it cannot affect another target or a host build script.
            *key = format!("{key}_{suffix}");
        }
    }
}

pub(crate) fn apply_clippy_batch_prep(
    args: Vec<String>,
    preps: &[BlessedPrep],
) -> Result<Vec<String>, SoldrError> {
    let mut batch = BlessedPrep::default();
    for prep in preps {
        let mut target_env = std::collections::BTreeMap::<String, String>::new();
        for (key, value) in &prep.env {
            let combined = if flag_global_key(key).is_some() {
                merge_flag_values(value, target_env.get(key).map(String::as_str), None)
            } else {
                value.clone()
            };
            target_env.insert(key.clone(), combined);
        }
        for (key, value) in target_env {
            if let Some((_, existing)) = batch.env.iter().find(|(name, _)| name == &key) {
                if existing != &value {
                    return Err(SoldrError::Other(format!(
                        "conflicting SDK environment for a batched multi-target lint: {key}"
                    )));
                }
            } else {
                batch.env.push((key, value));
            }
        }
        for dir in prep.path_prefix() {
            if !batch.path_dirs.contains(&dir) {
                batch.path_dirs.push(dir);
            }
        }
        batch.cargo_args.extend(prep.cargo_args.iter().cloned());
    }
    apply_to_process_target_scoped(&batch);
    Ok(crate::cli_dispatch::insert_cargo_config_args(
        args,
        &batch.cargo_args,
    ))
}
