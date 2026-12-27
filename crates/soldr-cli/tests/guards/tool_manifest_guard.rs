//! Enforce the typed `ToolManifest` boundary inside `crates/soldr-core/src/core/tools/`
//! (soldr#5524, soldr#5521, meta soldr#5511).
//!
//! Every tool package under `crates/soldr-core/src/core/tools/<tool>/`:
//! 1. Must be declared in `crates/soldr-core/src/core/tools/mod.rs` (and every
//!    declared module must exist on disk — no orphaned directories or dead mods).
//! 2. Must provide `manifest.rs` implementing `ToolManifest` with `fn render(`.
//! 3. Must provide golden argv unit tests in `manifest.rs` (or a sibling
//!    `manifest_tests.rs` / `*_manifest_tests.rs`) asserting rendered program/argv.
//! 4. Must keep ALL process/argv construction (`Command::new`, `ManagedCommand::new`,
//!    `CommandSpec::new`, `.arg(`, `.args(`) and raw argv escape hatches
//!    (`extra_args`, `raw_args`, or `fn run/exec/execute/invoke(..., args: &[&str])`)
//!    strictly inside `manifest.rs` or `*_manifest.rs` — NEVER inside client or
//!    executor modules (`mod.rs`, `repository.rs`, `fixture.rs`, `client.rs`, etc.).

use crate::common;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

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
    for _ in start..=j {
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
                for _ in i..k {
                    out.push(' ');
                }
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
    out.push(' ');
    let mut i = start + 1;
    while i < len {
        if bytes[i] == b'\\' && i + 1 < len {
            out.push(' ');
            out.push(if bytes[i + 1] == b'\n' { '\n' } else { ' ' });
            i += 2;
            continue;
        }
        let b = bytes[i];
        out.push(if b == b'\n' { '\n' } else { ' ' });
        i += 1;
        if b == b'"' {
            break;
        }
    }
    i
}

/// Strip Rust line comments, block comments, and string literals while keeping
/// newlines intact so 1-based line numbers stay exact.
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

fn is_ident_before(bytes: &[u8], idx: usize) -> bool {
    idx > 0 && (bytes[idx - 1].is_ascii_alphanumeric() || bytes[idx - 1] == b'_')
}

fn is_manifest_file_name(file_name: &str) -> bool {
    file_name == "manifest.rs"
        || file_name.ends_with("_manifest.rs")
        || file_name == "manifest_tests.rs"
        || file_name.ends_with("_manifest_tests.rs")
}

/// Parse top-level `mod <name>;` / `pub mod <name>;` declarations from `tools/mod.rs`.
fn parse_declared_tool_mods(mod_rs_source: &str) -> BTreeSet<String> {
    let masked = mask_comments_and_strings(mod_rs_source);
    let mut mods = BTreeSet::new();
    for line in masked.lines() {
        let trimmed = line.trim();
        let rest = trimmed
            .strip_prefix("pub mod ")
            .or_else(|| trimmed.strip_prefix("pub(crate) mod "))
            .or_else(|| trimmed.strip_prefix("pub(super) mod "))
            .or_else(|| trimmed.strip_prefix("mod "));
        if let Some(after) = rest {
            if let Some(name) = after.strip_suffix(';') {
                let ident = name.trim();
                if !ident.is_empty()
                    && ident
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_')
                {
                    mods.insert(ident.to_owned());
                }
            }
        }
    }
    mods
}

/// Check one non-manifest `.rs` file inside `crates/soldr-core/src/core/tools/<tool>/`
/// for forbidden process/argv construction or raw argv escape hatches.
fn audit_client_source(rel_path: &str, raw_source: &str, is_fixture_module: bool) -> Vec<String> {
    // Fixture helpers (`fixture.rs`) are test-only modules themselves, so check
    // the entire file; for regular client modules, strip inline `#[cfg(test)]`
    // unit tests while preserving line numbers.
    let scoped = if is_fixture_module {
        raw_source.to_owned()
    } else {
        crate::cfg_test_strip::strip_cfg_test_items(raw_source)
    };
    let masked = mask_comments_and_strings(&scoped);
    let mut violations = Vec::new();

    for (idx, line) in masked.lines().enumerate() {
        let lineno = idx + 1;
        for token in ["Command::new(", "ManagedCommand::new(", "CommandSpec::new("] {
            if contains_standalone_token(line, token) {
                violations.push(format!(
                    "{rel_path}:{lineno}: process construction `{token}` is forbidden outside \
                     `manifest.rs` / `*_manifest.rs` (soldr#5524)"
                ));
            }
        }
        for method in [".arg(", ".args("] {
            if line.contains(method) {
                violations.push(format!(
                    "{rel_path}:{lineno}: ad-hoc argv assembly `{method}` is forbidden outside \
                     `manifest.rs` / `*_manifest.rs` (soldr#5524)"
                ));
            }
        }
        for escape in ["extra_args", "raw_args"] {
            if contains_ident(line, escape) {
                violations.push(format!(
                    "{rel_path}:{lineno}: raw argv escape hatch `{escape}` is forbidden in typed \
                     tool clients (soldr#5524)"
                ));
            }
        }
        if has_raw_argv_exec_signature(line) {
            violations.push(format!(
                "{rel_path}:{lineno}: client execution method accepting raw `&[&str]` / \
                 `&[OsString]` argv is forbidden; accept a typed request enum instead (soldr#5524)"
            ));
        }
    }

    violations
}

fn contains_standalone_token(line: &str, token: &str) -> bool {
    let mut rest = line;
    while let Some(pos) = rest.find(token) {
        let abs = line.len() - rest.len() + pos;
        let before = line[..abs].chars().next_back();
        if !before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') {
            return true;
        }
        rest = &rest[pos + token.len()..];
    }
    false
}

fn contains_ident(line: &str, ident: &str) -> bool {
    let mut rest = line;
    while let Some(pos) = rest.find(ident) {
        let abs = line.len() - rest.len() + pos;
        let before = line[..abs].chars().next_back();
        let after = line[abs + ident.len()..].chars().next();
        let left_ok = !before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        let right_ok = !after.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        if left_ok && right_ok {
            return true;
        }
        rest = &rest[pos + ident.len()..];
    }
    false
}

fn has_raw_argv_exec_signature(line: &str) -> bool {
    let trimmed = line.trim();
    let is_exec_fn = ["fn run(", "fn exec(", "fn execute(", "fn invoke("]
        .iter()
        .any(|sig| trimmed.contains(sig));
    if !is_exec_fn {
        return false;
    }
    trimmed.contains("&[&str]")
        || trimmed.contains("&[&'a str]")
        || trimmed.contains("&[OsString]")
        || trimmed.contains("&[&OsStr]")
}

/// Check one tool package directory `tools/<tool>/` for the full `#5524` contract.
fn audit_tool_package(tool_name: &str, tool_dir: &Path) -> Vec<String> {
    let mut violations = Vec::new();
    let manifest_path = tool_dir.join("manifest.rs");
    if !manifest_path.is_file() {
        violations.push(format!(
            "tools/{tool_name}: missing required `manifest.rs` implementing `ToolManifest` (soldr#5524)"
        ));
    } else if let Ok(manifest_text) = std::fs::read_to_string(&manifest_path) {
        let masked = mask_comments_and_strings(&manifest_text);
        let has_impl = masked.contains("ToolManifest for ");
        let has_render = masked.contains("fn render(");
        if !has_impl || !has_render {
            violations.push(format!(
                "tools/{tool_name}/manifest.rs: must implement `ToolManifest` with `fn render(...)` (soldr#5524)"
            ));
        }

        // Golden argv unit tests may live in `manifest.rs`, `manifest_tests.rs`,
        // or any `*_manifest_tests.rs` sibling.
        let mut test_corpus = manifest_text;
        if let Ok(entries) = std::fs::read_dir(tool_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                let name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or_default();
                if name == "manifest_tests.rs" || name.ends_with("_manifest_tests.rs") {
                    if let Ok(extra) = std::fs::read_to_string(&path) {
                        test_corpus.push('\n');
                        test_corpus.push_str(&extra);
                    }
                }
            }
        }
        let has_test_attr = test_corpus.contains("#[test]");
        let has_render_call = test_corpus.contains(".render(") || test_corpus.contains("render_");
        let has_argv_assert = test_corpus.contains("get_args")
            || test_corpus.contains("args_of")
            || test_corpus.contains("get_program");
        if !(has_test_attr && has_render_call && has_argv_assert) {
            violations.push(format!(
                "tools/{tool_name}/manifest.rs: must include golden argv unit tests (`#[test]` \
                 asserting `.render(...)` + `get_args()`/`get_program()`) (soldr#5524)"
            ));
        }
    }

    // Recursively inspect every `.rs` file in the tool package.
    let mut rs_files = Vec::new();
    collect_rs_files(tool_dir, &mut rs_files);
    rs_files.sort();
    for path in rs_files {
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if is_manifest_file_name(file_name) {
            continue;
        }
        let rel = path
            .strip_prefix(tool_dir.parent().unwrap_or(tool_dir))
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let is_fixture = file_name == "fixture.rs" || file_name.ends_with("_fixture.rs");
        if let Ok(text) = std::fs::read_to_string(&path) {
            violations.extend(audit_client_source(
                &format!("tools/{rel}"),
                &text,
                is_fixture,
            ));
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

fn audit_tools_root(tools_root: &Path) -> Vec<String> {
    let mut violations = Vec::new();
    let mod_rs = tools_root.join("mod.rs");
    let Ok(mod_source) = std::fs::read_to_string(&mod_rs) else {
        violations.push(format!(
            "{}: missing tools root `mod.rs`",
            tools_root.display()
        ));
        return violations;
    };

    let declared_mods = parse_declared_tool_mods(&mod_source);
    let mut actual_dirs = BTreeSet::new();

    if let Ok(entries) = std::fs::read_dir(tools_root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                    actual_dirs.insert(name.to_owned());
                }
            }
        }
    }

    for dir_name in &actual_dirs {
        if !declared_mods.contains(dir_name) {
            violations.push(format!(
                "tools/{dir_name}: orphaned tool directory is not declared in `tools/mod.rs` \
                 (soldr#5521, soldr#5524)"
            ));
        }
    }
    for mod_name in &declared_mods {
        let dir_path = tools_root.join(mod_name);
        let file_path = tools_root.join(format!("{mod_name}.rs"));
        if !dir_path.is_dir() && !file_path.is_file() {
            violations.push(format!(
                "tools/mod.rs: declares `mod {mod_name};` but neither `tools/{mod_name}/` nor \
                 `tools/{mod_name}.rs` exists (soldr#5521)"
            ));
        }
    }

    for tool_name in &actual_dirs {
        violations.extend(audit_tool_package(tool_name, &tools_root.join(tool_name)));
    }

    violations
}

#[test]
fn typed_tools_enforce_manifest_boundary_and_golden_tests() {
    let tools_root = common::workspace_root().join("crates/soldr-core/src/core/tools");
    if !tools_root.is_dir() {
        // Pre-built archived test run without a checkout: skip like other source guards.
        return;
    }
    let violations = audit_tools_root(&tools_root);
    assert!(
        violations.is_empty(),
        "ToolManifest boundary guard failed (soldr#5524):\n  - {}\n\n\
         Move all argv/Command construction into `manifest.rs` (or `*_manifest.rs`) \
         and ensure every tool under `crates/soldr-core/src/core/tools/` implements \
         `ToolManifest` with golden argv unit tests.",
        violations.join("\n  - ")
    );
}

#[test]
fn red_to_green_rejects_argv_and_command_construction_in_client_files() {
    let bad_client = r#"
        pub struct GitClient;
        impl GitClient {
            pub fn status(&self) {
                let mut c = ManagedCommand::new("git", ChildEnvPolicy::Probe).into_command();
                c.arg("-c").args(["status", "--porcelain"]);
            }
            fn run(&self, args: &[&str]) -> Option<String> {
                let _ = Command::new("git");
                None
            }
        }
        pub struct BadOpts {
            pub extra_args: Vec<String>,
        }
    "#;
    let violations = audit_client_source("tools/git/repository.rs", bad_client, false);
    assert!(
        violations
            .iter()
            .any(|v| v.contains("ManagedCommand::new(")),
        "expected ManagedCommand::new violation, got: {violations:?}"
    );
    assert!(
        violations.iter().any(|v| v.contains("Command::new(")),
        "expected Command::new violation, got: {violations:?}"
    );
    assert!(
        violations.iter().any(|v| v.contains(".arg(")),
        "expected .arg( violation, got: {violations:?}"
    );
    assert!(
        violations.iter().any(|v| v.contains(".args(")),
        "expected .args( violation, got: {violations:?}"
    );
    assert!(
        violations.iter().any(|v| v.contains("extra_args")),
        "expected extra_args escape-hatch violation, got: {violations:?}"
    );
    assert!(
        violations.iter().any(|v| v.contains("raw `&[&str]`")),
        "expected raw argv run signature violation, got: {violations:?}"
    );
}

#[test]
fn ignores_comments_strings_and_pure_parsers_in_client_files() {
    let clean_client = r#"
        //! Comments mentioning Command::new("git") and cmd.arg("-c") and extra_args.
        pub struct CargoFilter;
        impl CargoFilter {
            // Pure flag parser (NOT an execution method) is allowed.
            pub fn from_cargo_args(args: &[String]) -> Self {
                let _doc = "Command::new(\"git\").arg(\"-c\").args([\"status\"])";
                let _ = args;
                Self
            }
        }
        #[cfg(test)]
        mod tests {
            #[test]
            fn unit_test_does_not_trip_client_guard() {
                let _ = std::process::Command::new("true").arg("ok");
            }
        }
    "#;
    let violations = audit_client_source("tools/cargo/mod.rs", clean_client, false);
    assert!(
        violations.is_empty(),
        "expected clean client to pass, got: {violations:?}"
    );
}

#[test]
fn red_to_green_fixture_module_cannot_construct_argv_while_fixture_manifest_can() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let tools_root = tmp.path();
    let tool = tools_root.join("demo");
    std::fs::create_dir_all(&tool).unwrap();
    std::fs::write(tools_root.join("mod.rs"), "pub mod demo;\n").unwrap();
    std::fs::write(
        tool.join("manifest.rs"),
        r#"
            impl ToolManifest for Manifest {
                fn render(&self, req: Req) -> Command {
                    let mut c = ManagedCommand::new("demo", ChildEnvPolicy::Probe).into_command();
                    c.arg("--version");
                    c
                }
            }
            #[cfg(test)]
            mod tests {
                #[test]
                fn golden() {
                    let cmd = Manifest.render(Req::Version);
                    assert_eq!(cmd.get_program(), "demo");
                    assert!(cmd.get_args().eq(["--version"]));
                }
            }
        "#,
    )
    .unwrap();
    std::fs::write(
        tool.join("fixture_manifest.rs"),
        r#"
            pub(super) fn render() -> Command {
                let mut c = ManagedCommand::new("demo", ChildEnvPolicy::Probe).into_command();
                c.args(["init"]);
                c
            }
        "#,
    )
    .unwrap();
    std::fs::write(
        tool.join("fixture.rs"),
        r#"
            pub fn init() {
                let mut c = Command::new("demo");
                c.arg("init");
            }
        "#,
    )
    .unwrap();

    // RED: fixture.rs builds argv directly.
    let red = audit_tools_root(tools_root);
    assert!(
        red.iter()
            .any(|v| v.contains("tools/demo/fixture.rs") && v.contains("Command::new(")),
        "expected fixture.rs failure, got: {red:?}"
    );

    // GREEN: fixture.rs delegates to fixture_manifest::render().
    std::fs::write(
        tool.join("fixture.rs"),
        "pub fn init() { let _ = super::fixture_manifest::render(); }\n",
    )
    .unwrap();
    let green = audit_tools_root(tools_root);
    assert!(
        green.is_empty(),
        "expected clean tool package to pass, got: {green:?}"
    );
}

#[test]
fn red_to_green_rejects_missing_manifest_orphan_dir_and_missing_golden_tests() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let tools_root = tmp.path();
    std::fs::create_dir_all(tools_root.join("orphan")).unwrap();
    std::fs::create_dir_all(tools_root.join("notest")).unwrap();
    std::fs::write(
        tools_root.join("mod.rs"),
        "pub mod notest;\npub mod ghost;\n",
    )
    .unwrap();
    std::fs::write(
        tools_root.join("notest/manifest.rs"),
        "impl ToolManifest for M { fn render(&self, _: ()) -> Command { todo!() } }\n",
    )
    .unwrap();

    let violations = audit_tools_root(tools_root);
    assert!(
        violations
            .iter()
            .any(|v| v.contains("tools/orphan") && v.contains("orphaned")),
        "expected orphan dir failure, got: {violations:?}"
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("mod ghost") && v.contains("exists")),
        "expected missing mod failure, got: {violations:?}"
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("tools/orphan") && v.contains("missing required `manifest.rs`")),
        "expected missing manifest.rs failure, got: {violations:?}"
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("tools/notest/manifest.rs") && v.contains("golden argv")),
        "expected missing golden argv test failure, got: {violations:?}"
    );
}
