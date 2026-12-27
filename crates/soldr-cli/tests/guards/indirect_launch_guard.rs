//! Bidirectional zero-slack guards for indirect shell/interpreter launches
//! (soldr#5521) and remaining raw `git` invocations outside
//! `crates/soldr-core/src/core/tools/git/` (soldr#5512, soldr#5521).
//!
//! Both ratchets fail in BOTH directions:
//! - Adding a new site or growing an existing file's count fails immediately.
//! - Removing or migrating a site without lowering its baseline fails so slack
//!   can never silently accumulate.

use crate::common;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Designated explicit shell passthrough owner (soldr#5520).
const EXEMPT_SHELL_OWNER: &str = "crates/soldr-platform/src/platform/ops/shell.rs";

/// Designated typed Git tool owner (soldr#5512, soldr#5524).
const GIT_TOOL_OWNER_PREFIX: &str = "crates/soldr-core/src/core/tools/git/";

/// Exact zero-slack per-file baseline for production indirect shell/interpreter
/// launches (`sh`, `bash`, `dash`, `zsh`, `cmd`, `powershell`, `pwsh`, `env`,
/// `python -c`, or variable-named shell constructors). Lower as sites migrate;
/// never raise.
const INDIRECT_LAUNCH_BASELINE: &[(&str, usize)] = &[
    ("crates/soldr-cli/src/optimize_detect.rs", 1),
    ("crates/soldr-core/src/defender.rs", 2),
];

/// Exact zero-slack per-file baseline for remaining production raw `git`
/// invocations outside `crates/soldr-core/src/core/tools/git/` (soldr#5512).
/// Every new Git call MUST use `soldr_core::core::tools::git::Git` (or
/// `ShallowCheckout` for shallow clones). Lower as legacy sites migrate; never
/// raise.
const RAW_GIT_LAUNCH_BASELINE: &[(&str, usize)] = &[("crates/soldr-cli/src/verdict/key.rs", 1)];

const SHELL_EXECUTABLES: &[&str] = &[
    "sh",
    "bash",
    "dash",
    "zsh",
    "cmd",
    "cmd.exe",
    "powershell",
    "powershell.exe",
    "pwsh",
    "pwsh.exe",
    "env",
];

const SHELL_VAR_TOKENS: &[&str] = &["powershell", "pwsh", "cmd_exe", "shell"];

#[derive(Debug, Default, PartialEq, Eq)]
struct RatchetOutcome {
    exceeded: Vec<String>,
    stale: Vec<String>,
}

fn evaluate_ratchet(
    actual_per_file: &BTreeMap<String, usize>,
    baseline: &BTreeMap<&str, usize>,
    label: &str,
) -> RatchetOutcome {
    let mut outcome = RatchetOutcome::default();
    for (file, &actual) in actual_per_file {
        let expected = baseline.get(file.as_str()).copied().unwrap_or(0);
        if actual > expected {
            outcome.exceeded.push(format!(
                "  {file}: found {actual} {label} site(s) (baseline: {expected})"
            ));
        } else if actual < expected {
            outcome.stale.push(format!(
                "  {file}: found {actual} {label} site(s), below baseline {expected} — tighten or remove `(\"{file}\", {expected})`"
            ));
        }
    }
    for (&file, &expected) in baseline {
        if !actual_per_file.contains_key(file) && expected > 0 {
            outcome.stale.push(format!(
                "  {file}: baseline expects {expected} {label} site(s) but found 0 — remove the stale entry"
            ));
        }
    }
    outcome
}

fn collect_production_sources(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if path
                .file_name()
                .is_some_and(|name| name == "target" || name == "tests")
            {
                continue;
            }
            collect_production_sources(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            let file_name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            if file_name == "tests.rs" || file_name.ends_with("_tests.rs") {
                continue;
            }
            out.push(path);
        }
    }
}

/// Extract constructor arguments for every `Command::new(...)`,
/// `ManagedCommand::new(...)`, and `CommandSpec::new(...)` on `code_line`.
fn command_constructor_first_args(code_line: &str) -> Vec<&str> {
    let mut out = Vec::new();
    for ctor in ["Command::new(", "ManagedCommand::new(", "CommandSpec::new("] {
        let mut rest = code_line;
        while let Some(idx) = rest.find(ctor) {
            let abs = code_line.len() - rest.len() + idx;
            let prev = code_line[..abs].chars().next_back();
            let after_ctor = &rest[idx + ctor.len()..];
            if !prev.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') {
                if let Some(arg0) = first_call_arg(after_ctor) {
                    out.push(arg0.trim());
                }
            }
            rest = after_ctor;
        }
    }
    out
}

fn first_call_arg(after_open_paren: &str) -> Option<&str> {
    let bytes = after_open_paren.as_bytes();
    let mut depth = 0usize;
    let mut in_str = false;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate() {
        if in_str {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_str = false;
            }
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'(' | b'[' | b'{' => depth += 1,
            b')' if depth == 0 => return Some(&after_open_paren[..i]),
            b',' if depth == 0 => return Some(&after_open_paren[..i]),
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    Some(after_open_paren)
}

fn unquote_string_literal(arg: &str) -> Option<&str> {
    let trimmed = arg.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        Some(&trimmed[1..trimmed.len() - 1])
    } else {
        None
    }
}

fn basename_lower(prog: &str) -> String {
    prog.rsplit(['/', '\\'])
        .next()
        .unwrap_or(prog)
        .to_ascii_lowercase()
}

fn count_indirect_launches(source: &str) -> usize {
    let prod = crate::cfg_test_strip::strip_cfg_test_items(source);
    let mut total = 0usize;
    let lines: Vec<&str> = prod.lines().collect();
    for (idx, line) in lines.iter().enumerate() {
        let code = line.split("//").next().unwrap_or("");
        for arg0 in command_constructor_first_args(code) {
            if let Some(lit) = unquote_string_literal(arg0) {
                let base = basename_lower(lit);
                if SHELL_EXECUTABLES.contains(&base.as_str()) {
                    total += 1;
                } else if matches!(
                    base.as_str(),
                    "python" | "python3" | "python.exe" | "python3.exe"
                ) {
                    let window_end = (idx + 5).min(lines.len());
                    let window = lines[idx..window_end].join(" ");
                    if window.contains("\"-c\"") {
                        total += 1;
                    }
                }
            } else {
                let lower = arg0.to_ascii_lowercase();
                if SHELL_VAR_TOKENS.iter().any(|tok| lower.contains(tok)) {
                    total += 1;
                }
            }
        }
    }
    total
}

fn count_raw_git_launches(source: &str) -> usize {
    let prod = crate::cfg_test_strip::strip_cfg_test_items(source);
    let mut total = 0usize;
    for line in prod.lines() {
        let code = line.split("//").next().unwrap_or("");
        for arg0 in command_constructor_first_args(code) {
            if let Some(lit) = unquote_string_literal(arg0) {
                let base = basename_lower(lit);
                if matches!(base.as_str(), "git" | "git.exe") {
                    total += 1;
                }
            }
        }
    }
    total
}

#[test]
fn indirect_process_launches_obey_zero_slack_bidirectional_ratchet() {
    let root = common::workspace_root();
    let crates_dir = root.join("crates");
    if !crates_dir.is_dir() {
        return;
    }

    let mut files = Vec::new();
    for entry in std::fs::read_dir(&crates_dir)
        .expect("read crates/")
        .flatten()
    {
        let src_dir = entry.path().join("src");
        if src_dir.is_dir() {
            collect_production_sources(&src_dir, &mut files);
        }
    }
    assert!(
        files.len() >= 50,
        "walker found only {} Rust files; not reaching workspace",
        files.len()
    );

    let mut actual_indirect = BTreeMap::new();
    let mut actual_raw_git = BTreeMap::new();

    for path in files {
        let rel = path
            .strip_prefix(&root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let Ok(body) = std::fs::read_to_string(&path) else {
            continue;
        };
        if rel != EXEMPT_SHELL_OWNER {
            let count = count_indirect_launches(&body);
            if count > 0 {
                actual_indirect.insert(rel.clone(), count);
            }
        }
        if !rel.starts_with(GIT_TOOL_OWNER_PREFIX) {
            let git_count = count_raw_git_launches(&body);
            if git_count > 0 {
                actual_raw_git.insert(rel, git_count);
            }
        }
    }

    let indirect_baseline: BTreeMap<&str, usize> =
        INDIRECT_LAUNCH_BASELINE.iter().copied().collect();
    let indirect_outcome = evaluate_ratchet(
        &actual_indirect,
        &indirect_baseline,
        "indirect shell/interpreter launch",
    );
    assert!(
        indirect_outcome.exceeded.is_empty(),
        "Indirect process launch ratchet exceeded (soldr#5521):\n{}\n\n\
         Route external tools through a typed ToolManifest under \
         `crates/soldr-core/src/core/tools/` or explicit typed shell passthrough \
         (`soldr-platform`), never ad-hoc `sh -c` / `cmd /C` / `powershell -Command`.",
        indirect_outcome.exceeded.join("\n")
    );
    assert!(
        indirect_outcome.stale.is_empty(),
        "Indirect process launch ratchet has stale baseline entries (soldr#5521):\n{}\n\n\
         Lower or remove entries in `INDIRECT_LAUNCH_BASELINE` in \
         `crates/soldr-cli/tests/guards/indirect_launch_guard.rs` so slack cannot accumulate.",
        indirect_outcome.stale.join("\n")
    );

    let git_baseline: BTreeMap<&str, usize> = RAW_GIT_LAUNCH_BASELINE.iter().copied().collect();
    let git_outcome = evaluate_ratchet(&actual_raw_git, &git_baseline, "raw `git` launch");
    assert!(
        git_outcome.exceeded.is_empty(),
        "Raw `git` launch outside `crates/soldr-core/src/core/tools/git/` exceeded baseline \
         (soldr#5512, soldr#5521):\n{}\n\n\
         Use `soldr_core::core::tools::git::Git` (or `ShallowCheckout`) instead of raw \
         `Command::new(\"git\")` / `ManagedCommand::new(\"git\", ...)`.",
        git_outcome.exceeded.join("\n")
    );
    assert!(
        git_outcome.stale.is_empty(),
        "Raw `git` launch ratchet has stale baseline entries (soldr#5512, soldr#5521):\n{}\n\n\
         Lower or remove entries in `RAW_GIT_LAUNCH_BASELINE` in \
         `crates/soldr-cli/tests/guards/indirect_launch_guard.rs`.",
        git_outcome.stale.join("\n")
    );
}

#[test]
fn red_to_green_detects_shell_aliases_absolute_paths_python_c_and_raw_git() {
    let bad = r#"
        fn bad() {
            let _ = Command::new("/bin/sh").args(["-c", "echo hi"]);
            let _ = ManagedCommand::new("bash", ChildEnvPolicy::Probe);
            let _ = Command::new("C:\\Windows\\System32\\cmd.exe").args(["/C", "dir"]);
            let _ = Command::new("powershell.exe").args(["-Command", "Get-Date"]);
            let _ = Command::new("/usr/bin/env").args(["FOO=1", "bar"]);
            let _ = Command::new(powershell).args(["-NoProfile", "-Command", "1"]);
            let _ = Command::new("python3")
                .args(["-c", "print(1)"]);
        }
    "#;
    assert_eq!(count_indirect_launches(bad), 7);

    let bad_git = r#"
        fn raw_git() {
            let _ = Command::new("git");
            let _ = ManagedCommand::new("git.exe", ChildEnvPolicy::Probe);
            let _ = CommandSpec::new("/usr/bin/git");
        }
    "#;
    assert_eq!(count_raw_git_launches(bad_git), 3);
}

#[test]
fn ignores_comments_inert_text_direct_tools_and_cfg_test() {
    let clean = r#"
        // Command::new("sh") Command::new("git")
        fn clean() {
            let _msg = "sh -c echo && git status";
            let _ = Command::new("python3").args(["script.py"]);
            let _ = ManagedCommand::new("rustc", ChildEnvPolicy::Probe);
        }
        #[cfg(test)]
        mod tests {
            fn t() {
                let _ = Command::new("sh").args(["-c", "true"]);
                let _ = Command::new("git").args(["status"]);
            }
        }
    "#;
    assert_eq!(count_indirect_launches(clean), 0);
    assert_eq!(count_raw_git_launches(clean), 0);
}

#[test]
fn bidirectional_ratchet_fails_on_growth_and_stale_ceilings() {
    let baseline: BTreeMap<&str, usize> = [("a.rs", 2), ("b.rs", 1)].into_iter().collect();

    let exact: BTreeMap<String, usize> = [("a.rs".into(), 2), ("b.rs".into(), 1)]
        .into_iter()
        .collect();
    assert_eq!(
        evaluate_ratchet(&exact, &baseline, "indirect"),
        RatchetOutcome::default()
    );

    let grown: BTreeMap<String, usize> =
        [("a.rs".into(), 3), ("b.rs".into(), 1), ("new.rs".into(), 1)]
            .into_iter()
            .collect();
    let g = evaluate_ratchet(&grown, &baseline, "indirect");
    assert_eq!(g.exceeded.len(), 2);
    assert!(g.stale.is_empty());

    let shrunk: BTreeMap<String, usize> = [("a.rs".into(), 1)].into_iter().collect();
    let s = evaluate_ratchet(&shrunk, &baseline, "indirect");
    assert!(s.exceeded.is_empty());
    assert_eq!(s.stale.len(), 2);
}
