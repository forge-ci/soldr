//! `soldr env --target <triple-or-alias>` — print the complete blessed
//! cross-compile environment in shell-eval / shell-export / JSON form.
//! soldr#938; unified with `soldr prepare --github-env` in soldr#2304.
//!
//! One source of truth: this verb runs the same target preparation as
//! `soldr prepare` / `soldr build` (materializing the toolchain as
//! needed) and projects `prepare_github_env::exported_env_pairs` — the
//! exact `(key, value)` list the GitHub path writes to `$GITHUB_ENV`.
//! Before soldr#2304, this verb computed a second, divergent env (a
//! hardcoded linker guess that could contradict the blessed prep); the
//! divergent path is gone.
//!
//! Usage shapes:
//!
//! ```text
//! eval "$(soldr env --target mac-arm64)"
//! soldr env --target win-x64 --shell-export
//! soldr env --target linux-x64-musl --json
//! ```

use crate::core::env::{render_registry_schema_json, EnvKey, EnvVisibility};
use crate::core::{SoldrError, SoldrPaths};
use crate::target_alias::{resolve_soldr_target, ResolvedTarget, TargetSurface};

/// Subcommands under `soldr env` (soldr#4200).
#[derive(clap::Subcommand)]
pub(crate) enum EnvSubcommand {
    /// List registered environment variables, metadata, and current values.
    List {
        /// Include internal parent->child plumbing variables.
        #[arg(long)]
        all: bool,
        /// Emit machine-readable JSON (compatible with ci-lint GEN-035).
        #[arg(long)]
        json: bool,
        /// Emit deterministic metadata-only schema JSON (omits live env values;
        /// used to generate `docs/env.json`). Implies `--all` and `--json`.
        #[arg(long)]
        schema: bool,
    },
}

/// Dispatch `soldr env`: either `soldr env list` or `soldr env --target`.
pub(crate) async fn dispatch(
    action: Option<EnvSubcommand>,
    target: Option<String>,
    shell_export: bool,
    json: bool,
    plan_only: bool,
) -> Result<i32, SoldrError> {
    match action {
        Some(EnvSubcommand::List { all, json, schema }) => run_env_list(all, json, schema),
        None => {
            let target = target.ok_or_else(|| {
                SoldrError::Other(
                    "missing `--target <TRIPLE-OR-ALIAS>` (or run `soldr env list` to inspect registered env variables)"
                        .to_string(),
                )
            })?;
            run_env_command(&target, shell_export, json, plan_only).await
        }
    }
}

/// Credential values and proxy URLs with embedded authentication must
/// never reach diagnostics, including JSON and invalid-value messages.
/// These keys are opaque strings, so only presence matters to the listing.
#[expect(clippy::wildcard_enum_match_arm, reason = "baseline, soldr#5136")]
fn listed_value(key: EnvKey) -> Result<String, std::env::VarError> {
    match key {
        EnvKey::ActionsIdTokenRequestToken
        | EnvKey::ActionsIdTokenRequestUrl
        | EnvKey::ActionsRuntimeToken
        | EnvKey::ForgeArtifactDownloadToken
        | EnvKey::ForgeArtifactPurgeToken
        | EnvKey::ForgeArtifactUploadToken
        | EnvKey::GhToken
        | EnvKey::GithubToken
        | EnvKey::SetupSoldrGithubToken
        | EnvKey::SoldrAttestationReadToken
        | EnvKey::SoldrAttestationWriteToken
        | EnvKey::SoldrForgeToken
        | EnvKey::SoldrGithubToken
        | EnvKey::SoldrS3CacheAccessKey
        | EnvKey::SoldrS3CacheSecretKey
        | EnvKey::SoldrSettingsAuditToken
        | EnvKey::SoldrSnapshotRemoteToken
        | EnvKey::SoldrToolchainAuthToken
        | EnvKey::AllProxy
        | EnvKey::AllProxyLower
        | EnvKey::HttpProxy
        | EnvKey::HttpProxyLower
        | EnvKey::HttpsProxy
        | EnvKey::HttpsProxyLower
        | EnvKey::RunningProcessBrokerV1Traceparent
        | EnvKey::RunningProcessBrokerV1Tracestate
        | EnvKey::Goproxy => key.var().map(|_| "[redacted]".to_owned()),
        _ => key.var(),
    }
}

/// Render `soldr env list [--all] [--json] [--schema]` (soldr#4200).
pub fn run_env_list(all: bool, json: bool, schema: bool) -> Result<i32, SoldrError> {
    if schema {
        print!("{}", render_registry_schema_json());
        return Ok(0);
    }

    let keys: Vec<EnvKey> = EnvKey::ALL
        .iter()
        .copied()
        .filter(|key| all || key.meta().visibility == EnvVisibility::Public)
        .collect();

    if json {
        let entries: Vec<serde_json::Value> = keys
            .iter()
            .map(|&key| {
                let meta = key.meta();
                let raw = listed_value(key).ok();
                let (valid, error) = match raw.as_deref() {
                    Some(val) => match key.validate_raw(val) {
                        Ok(()) => (true, None),
                        Err(err) => (false, Some(err.to_string())),
                    },
                    None => (true, None),
                };
                serde_json::json!({
                    "name": meta.name,
                    "symbol": meta.symbol,
                    "type": meta.kind.as_str(),
                    "kind": meta.kind.as_str(),
                    "default": meta.default,
                    "owner": meta.owner.as_str(),
                    "visibility": meta.visibility.as_str(),
                    "help": meta.help,
                    "set": raw.is_some(),
                    "value": raw,
                    "valid": valid,
                    "error": error,
                })
            })
            .collect();
        let payload = serde_json::json!({
            "schema_version": 1,
            "keys": entries,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_default()
        );
        return Ok(0);
    }

    for key in keys {
        let meta = key.meta();
        let default = meta.default.unwrap_or("-");
        let status = match listed_value(key) {
            Ok(val) => match key.validate_raw(&val) {
                Ok(()) => format!("set={val:?} (ok)"),
                Err(err) => format!("set={val:?} (INVALID: {err})"),
            },
            Err(std::env::VarError::NotPresent) => "(unset)".to_string(),
            Err(std::env::VarError::NotUnicode(_)) => "(INVALID: non-UTF-8)".to_string(),
        };
        println!(
            "{}  [type={} owner={} vis={} default={}]  {}  -- {}",
            meta.name,
            meta.kind.as_str(),
            meta.owner.as_str(),
            meta.visibility.as_str(),
            default,
            status,
            meta.help
        );
    }
    Ok(0)
}

/// Run the `env` subcommand. Three output forms:
///
/// * Default (`--target X`): bare `KEY=VALUE` lines (sourceable via
///   `set -a` in shell or piped through `eval`).
/// * `--shell-export`: `export KEY=VALUE` lines.
/// * `--json`: stable JSON `{ schema_version: 1, target: …, env: { … } }`.
pub async fn run_env_command(
    target_input: &str,
    shell_export: bool,
    json: bool,
    plan_only: bool,
) -> Result<i32, SoldrError> {
    let resolved = resolve_env_target(target_input)?;

    // `--plan-only` (requires --json): resolution/introspection without
    // materializing anything — the alias-parity tests and IDE tooling
    // probe all sixteen canonical inputs this way, which must not cost
    // eight toolchain downloads. `env` is null so the payload can never
    // be mistaken for the prepared environment.
    if plan_only {
        let target_plan = crate::target_lifecycle::plan(&resolved.rust_triple)?;
        let payload = serde_json::json!({
            "schema_version": 1,
            "command": "env",
            "input": resolved.input,
            "rust_triple": resolved.rust_triple,
            "via_alias": resolved.via_alias,
            "env": serde_json::Value::Null,
            "target_plan": target_plan,
        });
        println!("{}", serde_json::to_string(&payload).unwrap_or_default());
        return Ok(0);
    }

    // soldr#2554 contract: machine-readable mode suppresses every
    // unsolicited diagnostic — including the fetch/installer progress
    // the preparation below may emit. The marker is process-internal;
    // eval callers of the shell formats keep normal progress on stderr.
    if json {
        crate::core::EnvKey::SoldrInternalQuietDiagnostics.set_var("1");
    }
    let paths = SoldrPaths::new()?;
    let prep = crate::target_lifecycle::prepare_target(&paths, &resolved.rust_triple, &[]).await?;
    let scope = crate::prepare_github_env::TargetScope::for_current_host(&resolved.rust_triple);
    let pairs = crate::prepare_github_env::exported_env_pairs(&prep, &scope)?;

    if json {
        let target_plan = crate::target_lifecycle::plan(&resolved.rust_triple)?;
        let env: serde_json::Map<String, serde_json::Value> = pairs
            .iter()
            .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
            .collect();
        let payload = serde_json::json!({
            "schema_version": 1,
            "command": "env",
            "input": resolved.input,
            "rust_triple": resolved.rust_triple,
            "via_alias": resolved.via_alias,
            "env": env,
            "target_plan": target_plan,
        });
        println!("{}", serde_json::to_string(&payload).unwrap_or_default());
    } else if shell_export {
        for (k, v) in &pairs {
            println!("export {k}={}", shell_quote(v));
        }
    } else {
        for (k, v) in &pairs {
            println!("{k}={}", shell_quote(v));
        }
    }
    Ok(0)
}

/// Resolve `soldr env`'s `--target` value, naming the `env` surface
/// (soldr#3390) if resolution fails — the resolver's bare `Display` carries
/// no verb, so an unmapped error used to fall back to naming `soldr build`,
/// a command this caller never ran.
fn resolve_env_target(input: &str) -> Result<ResolvedTarget, SoldrError> {
    resolve_soldr_target(input).map_err(|err| err.into_soldr_error(TargetSurface::Env))
}

/// Quote a value for safe `eval` consumption — wrap in single
/// quotes, escape any embedded single-quotes. Same convention `bash`
/// uses in its `$'…'` form.
fn shell_quote(value: &str) -> String {
    if value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '/' || c == '_' || c == '-' || c == '.')
    {
        // Bare value is safe to emit unquoted.
        return value.to_string();
    }
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_quote_strips_bare_alnum() {
        assert_eq!(shell_quote("plain123"), "plain123");
        assert_eq!(shell_quote("/usr/local/bin"), "/usr/local/bin");
        // Anything with a space or special character gets wrapped.
        assert_eq!(shell_quote("with space"), "'with space'");
        assert_eq!(shell_quote("don't"), "'don'\\''t'");
    }

    // soldr#3390: `resolve_env_target` used to fall through to `AliasError`'s
    // unrendered `Display`, which named `soldr build` -- a command `soldr env`
    // never ran. RED on `main`.
    #[test]
    fn an_unknown_target_names_the_env_surface() {
        let error = resolve_env_target("win-armm").unwrap_err();
        let message = error.to_string();
        assert!(
            message.starts_with("soldr env --target `win-armm`"),
            "{message}"
        );
        assert!(!message.contains("soldr build"), "{message}");
    }
}
