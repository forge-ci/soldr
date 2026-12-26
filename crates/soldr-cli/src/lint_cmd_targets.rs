//! Target-flag extraction and triple resolution for `soldr lint` (soldr#3378,
//! soldr#5135).

use crate::core::{SoldrError, TargetSpec};

/// Extract Soldr's `--target <value>` (repeatable, both `--target` /
/// `--target=` spellings) and `--host-only` flags out of a cargo scope,
/// leaving everything else in place and order-preserved.
pub(super) fn extract_target_flags(
    scope: &mut Vec<String>,
) -> Result<(Vec<TargetSpec>, bool), SoldrError> {
    let mut explicit = Vec::new();
    let mut host_only = false;
    let mut out = Vec::with_capacity(scope.len());
    let mut index = 0;
    while index < scope.len() {
        let arg = scope[index].clone();
        if arg == "--host-only" {
            host_only = true;
            index += 1;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--target=") {
            explicit.push(parse_lint_target_spec(value)?);
            index += 1;
            continue;
        }
        if arg == "--target" {
            let value = scope
                .get(index + 1)
                .cloned()
                .ok_or_else(|| SoldrError::Other("lint: --target requires a value".into()))?;
            explicit.push(parse_lint_target_spec(&value)?);
            index += 2;
            continue;
        }
        out.push(arg);
        index += 1;
    }
    *scope = out;
    if host_only && !explicit.is_empty() {
        return Err(SoldrError::Other(
            "lint: --host-only cannot be combined with --target".into(),
        ));
    }
    Ok((explicit, host_only))
}

fn parse_lint_target_spec(raw: &str) -> Result<TargetSpec, SoldrError> {
    TargetSpec::parse(raw)
        .map_err(|err| SoldrError::Other(format!("lint: invalid --target `{raw}`: {err}")))
}

/// Resolve raw `--target` values (soldr aliases or bare Rust triples) to Rust
/// triples, dropping the host's own triple (Clippy already type-checks the
/// host natively) and de-duplicating while preserving order.
pub(super) fn resolve_target_triples(raw: &[String]) -> Result<Vec<String>, SoldrError> {
    let host = crate::pyo3_detect::host_triple();
    let mut resolved = Vec::with_capacity(raw.len());
    for value in raw {
        let target = crate::target_alias::resolve_soldr_target(value)
            .map_err(|err| err.into_soldr_error(crate::target_alias::TargetSurface::Lint))?;
        if target.rust_triple == host {
            continue;
        }
        let triple = target.rust_triple.triple();
        if !resolved.contains(&triple) {
            resolved.push(triple);
        }
    }
    Ok(resolved)
}
