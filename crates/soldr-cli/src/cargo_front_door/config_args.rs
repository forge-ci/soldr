//! Placement of Cargo config overrides around nested cargo subcommands.

/// True when any Cargo `--config` option appears before `--`.
pub(super) fn has_config_arg_before_separator(args: &[String]) -> bool {
    soldr_core::cargo_args::CargoInvocation::parse(args).has_config_before_separator()
}

/// True when `args` (starting at the Cargo subcommand) already passes
/// `--config <value>` or `--config=<value>` before `--`.
pub(super) fn has_config_value_before_separator(
    subcommand_and_rest: &[String],
    value: &std::ffi::OsStr,
) -> bool {
    let Some(expected) = value.to_str() else {
        return false;
    };
    soldr_core::cargo_args::CargoInvocation::parse(subcommand_and_rest)
        .config_overrides
        .iter()
        .any(|existing| existing == expected)
}

/// Partition `args` into `(non_config_args, config_args)`, preserving order
/// and never crossing `--`.
pub(crate) fn extract_config_args(args: &[String]) -> (Vec<String>, Vec<String>) {
    soldr_core::cargo_args::extract_config_args(args)
}

pub(super) fn insert_cargo_global_args(args: &[String], cargo_args: &[String]) -> Vec<String> {
    soldr_core::cargo_args::insert_global_args(args, cargo_args)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argvec(args: &str) -> Vec<String> {
        args.split_whitespace().map(str::to_string).collect()
    }

    #[test]
    fn inserts_after_nextest_archive_subcommand() {
        let args = argvec(
            "--manifest-path Cargo.toml nextest --color never archive --target x86_64-apple-darwin",
        );
        let cargo_args = vec![
            "--config".to_string(),
            "target.x86_64-apple-darwin.mimalloc.rustc-link-lib=[\"static=mimalloc\"]".to_string(),
        ];

        let got = insert_cargo_global_args(&args, &cargo_args);

        assert_eq!(
            got,
            argvec("--manifest-path Cargo.toml nextest --color never archive --config target.x86_64-apple-darwin.mimalloc.rustc-link-lib=[\"static=mimalloc\"] --target x86_64-apple-darwin")
        );
    }

    // soldr#2493 RED case: this is the exact invocation `_build-and-test.yml`
    // runs now that the suite executes under nextest, and it failed CI with
    // `error: unexpected argument '--config' found` before `run` joined the
    // build-verb list.
    #[test]
    fn inserts_after_nextest_run_subcommand() {
        let args =
            argvec("nextest run --workspace --lib --tests --target x86_64-unknown-linux-gnu");
        let cargo_args = vec![
            "--config".to_string(),
            "build.rustc-wrapper=\"soldr\"".to_string(),
        ];

        let got = insert_cargo_global_args(&args, &cargo_args);

        assert_eq!(
            got,
            argvec(
                "nextest run --config build.rustc-wrapper=\"soldr\" --workspace --lib --tests --target x86_64-unknown-linux-gnu"
            )
        );
    }

    #[test]
    fn inserts_after_nextest_list_subcommand() {
        let args = argvec("nextest list --workspace");
        let cargo_args = vec!["--config".to_string(), "build.jobs=2".to_string()];

        let got = insert_cargo_global_args(&args, &cargo_args);

        assert_eq!(
            got,
            argvec("nextest list --config build.jobs=2 --workspace")
        );
    }

    #[test]
    fn stays_before_regular_cargo_subcommand() {
        let args = argvec("--manifest-path Cargo.toml build --target x86_64-apple-darwin");
        let cargo_args = vec![
            "--config".to_string(),
            "target.x86_64-apple-darwin.mimalloc.rustc-link-lib=[\"static=mimalloc\"]".to_string(),
        ];

        let got = insert_cargo_global_args(&args, &cargo_args);

        assert_eq!(
            got,
            argvec("--manifest-path Cargo.toml --config target.x86_64-apple-darwin.mimalloc.rustc-link-lib=[\"static=mimalloc\"] build --target x86_64-apple-darwin")
        );
    }

    #[test]
    fn joins_post_subcommand_configs_to_avoid_cargo_clap_global_drop() {
        let args = argvec(
            "--config net.retry=0 test --config target.x86_64-unknown-linux-gnu.lzma.rustc-link-lib=[\"static=lzma\"] --workspace",
        );
        let cargo_args = vec![
            "--config".to_string(),
            "target.x86_64-unknown-linux-gnu.runner=[\"shim\"]".to_string(),
        ];

        let got = insert_cargo_global_args(&args, &cargo_args);

        assert_eq!(
            got,
            argvec(
                "test --config target.x86_64-unknown-linux-gnu.runner=[\"shim\"] --config net.retry=0 --config target.x86_64-unknown-linux-gnu.lzma.rustc-link-lib=[\"static=lzma\"] --workspace"
            )
        );
    }
}
