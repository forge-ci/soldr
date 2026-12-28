//! Enforce the typed tool manifest & immutable passthrough boundary across
//! `crates/soldr-cli/src/` production code (`soldr#5724`, meta `soldr#5511`).
//!
//! Zero allowlist entries:
//! 1. Production modules in `crates/soldr-cli/src/` must never call
//!    `ManagedCommand::new`, `Command::new`, or `CommandSpec::new` directly.
//! 2. Production modules in `crates/soldr-cli/src/` must never mutate command
//!    argv via `.arg(`, `.args(`, `::arg(`, or `::args(` (including post-render
//!    mutations on `PassthroughCommand` outputs).
//!
//! Pre-expansion scanning (stripping `#[cfg(test)]` items via `cfg_test_strip`)
//! covers inactive `#[cfg(target_os = ...)]` branches in addition to the
//! compiler-resolved `BAN_TOOL_ARGV_OUTSIDE_MANIFEST` Dylint pass.

use std::path::{Path, PathBuf};

use crate::common;

const CLI_SRC_ROOT: &str = "crates/soldr-cli/src";

/// Test-only helper modules declared under `#[cfg(test)]` in `lib.rs` whose
/// filenames do not end in `_tests.rs`.
const CFG_TEST_ONLY_FILES: &[&str] = &["crates/soldr-cli/src/test_search_path.rs"];

fn is_ident_before(bytes: &[u8], idx: usize) -> bool {
    idx > 0 && (bytes[idx - 1].is_ascii_alphanumeric() || bytes[idx - 1] == b'_')
}

fn skip_block_comment(bytes: &[u8], start: usize, out: &mut String) -> usize {
    let len = bytes.len();
    let mut depth = 1usize;
    out.push_str("  ");
    let mut i = start + 2;
    while i < len && depth > 0 {
        if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            depth += 1;
            out.push_str("  ");
            i += 2;
        } else if bytes[i] == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
            depth -= 1;
            out.push_str("  ");
            i += 2;
        } else {
            out.push(if bytes[i] == b'\n' { '\n' } else { ' ' });
            i += 1;
        }
    }
    i
}

fn try_skip_raw_string(bytes: &[u8], start: usize, out: &mut String) -> Option<usize> {
    let len = bytes.len();
    if is_ident_before(bytes, start) {
        return None;
    }
    let r_start = if bytes[start] == b'b' && start + 1 < len && bytes[start + 1] == b'r' {
        start + 1
    } else if bytes[start] == b'r' {
        start
    } else {
        return None;
    };
    let mut j = r_start + 1;
    let mut hashes = 0usize;
    while j < len && bytes[j] == b'#' {
        hashes += 1;
        j += 1;
    }
    if j >= len || bytes[j] != b'"' {
        return None;
    }
    out.push('"');
    for _ in start + 1..=j {
        out.push(' ');
    }
    let mut i = j + 1;
    while i < len {
        if bytes[i] == b'"' {
            let mut k = i + 1;
            let mut matched = 0usize;
            while k < len && matched < hashes && bytes[k] == b'#' {
                matched += 1;
                k += 1;
            }
            if matched == hashes {
                for _ in i..k.saturating_sub(1) {
                    out.push(' ');
                }
                out.push('"');
                return Some(k);
            }
        }
        out.push(if bytes[i] == b'\n' { '\n' } else { ' ' });
        i += 1;
    }
    Some(i)
}

fn skip_quoted_string(bytes: &[u8], start: usize, out: &mut String) -> usize {
    let len = bytes.len();
    out.push('"');
    let mut i = start + 1;
    while i < len {
        if bytes[i] == b'\\' && i + 1 < len {
            out.push(' ');
            out.push(if bytes[i + 1] == b'\n' { '\n' } else { ' ' });
            i += 2;
            continue;
        }
        let b = bytes[i];
        i += 1;
        if b == b'"' {
            out.push('"');
            break;
        }
        out.push(if b == b'\n' { '\n' } else { ' ' });
    }
    i
}

fn try_skip_char_literal(bytes: &[u8], start: usize, out: &mut String) -> Option<usize> {
    let len = bytes.len();
    if bytes[start] != b'\'' || start + 2 >= len {
        return None;
    }
    if bytes[start + 1] == b'\\' {
        let mut j = start + 2;
        while j < len && j < start + 12 {
            if bytes[j] == b'\n' {
                return None;
            }
            if bytes[j] == b'\'' {
                out.push('\'');
                for _ in start + 1..j {
                    out.push(' ');
                }
                out.push('\'');
                return Some(j + 1);
            }
            j += 1;
        }
        return None;
    }
    let mut j = start + 1;
    if bytes[j] == b'\'' || bytes[j] == b'\n' {
        return None;
    }
    j += 1;
    while j < len && (bytes[j] & 0b1100_0000) == 0b1000_0000 {
        j += 1;
    }
    if j < len && bytes[j] == b'\'' {
        out.push('\'');
        for _ in start + 1..j {
            out.push(' ');
        }
        out.push('\'');
        return Some(j + 1);
    }
    None
}

fn mask_comments_and_strings(source: &str) -> String {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;

    while i < len {
        if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            while i < len && bytes[i] != b'\n' {
                out.push(' ');
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i = skip_block_comment(bytes, i, &mut out);
            continue;
        }
        if let Some(next) = try_skip_raw_string(bytes, i, &mut out) {
            i = next;
            continue;
        }
        if let Some(next) = try_skip_char_literal(bytes, i, &mut out) {
            i = next;
            continue;
        }
        if bytes[i] == b'"' {
            i = skip_quoted_string(bytes, i, &mut out);
            continue;
        }
        let ch = source[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn contains_standalone_path(line: &str, token: &str) -> bool {
    let mut rest = line;
    while let Some(pos) = rest.find(token) {
        let abs = line.len() - rest.len() + pos;
        let before = line[..abs].chars().next_back();
        let after = line[abs + token.len()..].chars().next();
        let left_ok = !before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        let right_ok = !after.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        if left_ok && right_ok {
            return true;
        }
        rest = &rest[pos + token.len()..];
    }
    false
}

/// Returns true for non-process clap `#[command(group(clap::ArgGroup::new(...).args(...)))]`
/// attributes, which are derive-macro syntax rather than `Command::args` calls.
fn is_clap_attribute_line(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.starts_with("#[command(") || trimmed.starts_with("#[arg(")
}

/// Returns true for zero-argument getter calls like `plan.args()` (as opposed
/// to `cmd.args(iter)`).
fn has_non_empty_call_site(line: &str, method: &str) -> bool {
    let mut rest = line;
    while let Some(pos) = rest.find(method) {
        let after = rest[pos + method.len()..].trim_start();
        if !after.starts_with(')') {
            return true;
        }
        rest = &rest[pos + method.len()..];
    }
    false
}

fn audit_cli_production_source(rel_path: &str, raw_source: &str) -> Vec<String> {
    let scoped = crate::cfg_test_strip::strip_cfg_test_items(raw_source);
    let masked = mask_comments_and_strings(&scoped);
    let mut violations = Vec::new();

    for (idx, line) in masked.lines().enumerate() {
        let lineno = idx + 1;
        if is_clap_attribute_line(line) {
            continue;
        }
        for token in ["Command::new", "ManagedCommand::new", "CommandSpec::new"] {
            if contains_standalone_path(line, token) {
                violations.push(format!(
                    "{rel_path}:{lineno}: direct `{token}` is forbidden in `crates/soldr-cli/src/`; \
                     route through a typed ToolManifest or reviewed PassthroughCommand (soldr#5724)"
                ));
            }
        }
        for method in [".arg(", ".args(", "::arg(", "::args("] {
            if has_non_empty_call_site(line, method) {
                violations.push(format!(
                    "{rel_path}:{lineno}: ad-hoc argv mutation `{method}` is forbidden in \
                     `crates/soldr-cli/src/`; finalize argv before rendering a ToolManifest or \
                     PassthroughCommand once (soldr#5724)"
                ));
            }
        }
    }

    violations
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn soldr_cli_production_modules_forbid_direct_managed_command_and_argv_mutation() {
    let workspace = common::workspace_root();
    let cli_src = workspace.join(CLI_SRC_ROOT);
    if !cli_src.is_dir() {
        return;
    }

    let mut files = Vec::new();
    collect_rs_files(&cli_src, &mut files);
    files.sort();

    let mut violations = Vec::new();
    for path in files {
        let rel = path
            .strip_prefix(&workspace)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if file_name.ends_with("_tests.rs")
            || file_name == "tests.rs"
            || CFG_TEST_ONLY_FILES.contains(&rel.as_str())
        {
            continue;
        }
        let text = std::fs::read_to_string(&path).expect("read soldr-cli source");
        violations.extend(audit_cli_production_source(&rel, &text));
    }

    assert!(
        violations.is_empty(),
        "soldr-cli command boundary guard failed with {} violation(s) (soldr#5724):\n  - {}",
        violations.len(),
        violations.join("\n  - ")
    );
}

#[test]
fn red_to_green_rejects_managed_command_and_post_render_arg_mutation() {
    let bad = r#"
        pub fn run(tool: &std::path::Path, args: &[String]) {
            let mut c = ManagedCommand::new(tool, ChildEnvPolicy::Probe).into_command();
            c.arg("--check").args(args);
            let mut p = PassthroughCommand::from_program(PassthroughKind::UserExec, tool)
                .unwrap()
                .render_empty(ChildEnvPolicy::Passthrough);
            p.args(args);
        }
    "#;
    let violations = audit_cli_production_source("crates/soldr-cli/src/example.rs", bad);
    assert!(
        violations.iter().any(|v| v.contains("ManagedCommand::new")),
        "expected ManagedCommand::new violation, got: {violations:?}"
    );
    assert!(
        violations.iter().any(|v| v.contains(".arg(")),
        "expected .arg( violation, got: {violations:?}"
    );
    assert!(
        violations.iter().any(|v| v.contains(".args(")),
        "expected .args( violation, got: {violations:?}"
    );

    let good = r#"
        #[command(group(clap::ArgGroup::new("auth").required(true).args(["a", "b"])))]
        pub struct Cli;

        pub fn run(tool: &std::path::Path, args: &[String]) {
            let _ = PassthroughCommand::from_program(PassthroughKind::UserExec, tool)
                .unwrap()
                .render_strings(ChildEnvPolicy::Passthrough, args);
            let _ = plan.args();
        }
    "#;
    assert!(
        audit_cli_production_source("crates/soldr-cli/src/example.rs", good).is_empty(),
        "expected clean source to pass"
    );
}
