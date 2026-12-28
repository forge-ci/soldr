//! Placement of Cargo config overrides around nested cargo subcommands.

use super::{first_cargo_subcommand_index, first_nextest_verb_index};

/// nextest verbs that build the workspace and therefore accept Cargo's
/// `--config` passthrough. Verified against `cargo nextest <verb> --help`,
/// which lists `--config <KEY=VALUE>` separately from its own `--config-file`.
/// Non-build verbs (`show-config`, `self`) take no Cargo options, so they keep
/// the pre-`nextest` placement and would surface an error if one were injected
/// — which is the honest outcome, since the override could not apply anyway.
const NEXTEST_BUILD_VERBS: &[&str] = &["run", "list", "archive"];

/// True when any Cargo `--config` option appears before `--`.
pub(super) fn has_config_arg_before_separator(args: &[String]) -> bool {
    args.iter()
        .take_while(|arg| arg.as_str() != "--")
        .any(|arg| arg == "--config" || arg.starts_with("--config="))
}

/// Partition `args` into `(non_config_args, config_args)`, preserving order.
pub(crate) fn extract_config_args(args: &[String]) -> (Vec<String>, Vec<String>) {
    let mut rest = Vec::with_capacity(args.len());
    let mut configs = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg == "--config" {
            configs.push(arg.clone());
            if let Some(value) = args.get(index + 1) {
                configs.push(value.clone());
                index += 2;
            } else {
                index += 1;
            }
        } else if arg.starts_with("--config=") {
            configs.push(arg.clone());
            index += 1;
        } else {
            rest.push(arg.clone());
            index += 1;
        }
    }
    (rest, configs)
}

pub(super) fn insert_cargo_global_args(args: &[String], cargo_args: &[String]) -> Vec<String> {
    if cargo_args.is_empty() {
        return args.to_vec();
    }
    let cargo_subcommand = first_cargo_subcommand_index(args);
    // cargo-nextest owns the argument parser after Cargo dispatches the
    // `nextest` subcommand. Its build commands accept Cargo `--config`
    // overrides, but only after the inner verb. Injecting before `nextest`
    // makes nextest's top-level parser reject `--config` as a misspelling of
    // its unrelated `--config-file` option (soldr#2037).
    //
    // soldr#2493 widened this from `archive` alone to every build verb.
    // Retiring the per-test watchdog macro made `nextest run` the way the
    // suite is executed in CI, and `run` hit exactly the #2037 failure the
    // `archive` case was already fixed for:
    // `error: unexpected argument '--config' found`.
    if let Some(nextest_verb_index) = cargo_subcommand
        .filter(|&index| args.get(index).is_some_and(|arg| arg == "nextest"))
        .and_then(|index| first_nextest_verb_index(args, index))
        .filter(|&index| {
            args.get(index)
                .is_some_and(|arg| NEXTEST_BUILD_VERBS.contains(&arg.as_str()))
        })
    {
        let mut out = args.to_vec();
        let insert_at = nextest_verb_index + 1;
        out.splice(insert_at..insert_at, cargo_args.iter().cloned());
        return out;
    }

    // Cargo's Clap parser defines `--config` as `global = true`: when `--config`
    // appears BOTH before and after a Cargo subcommand (e.g. `cargo --config A
    // test --config B`), subcommand-level `--config` silently drops every
    // pre-subcommand `--config` (soldr#5688). Keep all `--config` flags on the
    // post-subcommand side whenever any post-subcommand `--config` is present.
    if let Some(sub_idx) = cargo_subcommand {
        let sub_name = args.get(sub_idx).map(String::as_str);
        if !matches!(sub_name, Some("nextest" | "dylint"))
            && has_config_arg_before_separator(cargo_args)
            && has_config_arg_before_separator(&args[sub_idx + 1..])
        {
            let (leading_non_config, leading_configs) = extract_config_args(&args[..sub_idx]);
            let mut out = Vec::with_capacity(args.len() + cargo_args.len());
            out.extend(leading_non_config);
            out.push(args[sub_idx].clone());
            out.extend(cargo_args.iter().cloned());
            out.extend(leading_configs);
            out.extend(args[sub_idx + 1..].iter().cloned());
            return out;
        }
    }

    let mut out = args.to_vec();
    let insert_at = cargo_subcommand.unwrap_or(0);
    out.splice(insert_at..insert_at, cargo_args.iter().cloned());
    out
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
