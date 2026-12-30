//! Bidirectional zero-slack guards for indirect shell/interpreter launches
//! (soldr#5521), raw launches of ANY registered fixed tool outside its
//! declared owner in `crates/soldr-core/src/core/tools/registry.json`
//! (soldr#5512, soldr#5521, soldr#5716), test-scope raw `git`/`tar`/spawned-`rustup`
//! launches, and production imports of `tools::git::fixture` (soldr#5728).
//!
//! All ratchets fail in BOTH directions:
//! - Adding a new site or growing an existing file's count fails immediately.
//! - Removing or migrating a site without lowering its baseline fails so slack
//!   can never silently accumulate.

use crate::common;
use soldr_cli::core::tools::registry::{find_tool_by_executable, registry, ToolRegistry};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Designated explicit shell passthrough owner (soldr#5520).
const EXEMPT_SHELL_OWNER: &str = "crates/soldr-platform/src/platform/ops/shell.rs";

/// Designated typed Git tool owner (soldr#5512, soldr#5524).
const GIT_TOOL_OWNER_PREFIX: &str = "crates/soldr-core/src/core/tools/git/";

/// Designated typed Archive (`tar`) tool owner (soldr#5519, soldr#5524).
const ARCHIVE_TOOL_OWNER_PREFIX: &str = "crates/soldr-cache/src/cache_lib/tools/archive/";

/// Designated typed Rustup tool owner (soldr#5517, soldr#5524).
const RUSTUP_TOOL_OWNER_PREFIX: &str = "crates/soldr-core/src/core/tools/rustup/";

/// Exact zero-slack per-file baseline for production indirect shell/interpreter
/// launches (`sh`, `bash`, `dash`, `zsh`, `cmd`, `powershell`, `pwsh`, `env`,
/// `python -c`, or variable-named shell constructors). Zeroed in soldr#5663;
/// never raise.
const INDIRECT_LAUNCH_BASELINE: &[(&str, usize)] = &[];

/// Exact zero-slack per-file baseline for production raw launches of ANY
/// registered `forbidden_fixed_tool` alias outside its declared owner in
/// `crates/soldr-core/src/core/tools/registry.json` (soldr#5512, soldr#5663,
/// generalized in soldr#5716). Never raise.
const RAW_REGISTERED_TOOL_LAUNCH_BASELINE: &[(&str, usize)] = &[];

/// Exact zero-slack per-file baseline for raw `git`, `tar`, and spawned
/// `rustup` invocations across ALL Rust unit & integration tests outside their
/// owning tool manifests (soldr#5728). Inert non-spawned `Command::new("rustup")`
/// env-inspection fixtures remain allowed. Never raise.
const TEST_RAW_TOOL_LAUNCH_BASELINE: &[(&str, usize)] = &[];

const SPAWN_MARKERS: &[&str] = &[
    ".output(",
    ".status(",
    ".spawn(",
    "wait::output_for(",
    "wait::status_for(",
    "wait::wait_for(",
    "command_output_with_timeout",
    "running_process::spawn(",
    "execute_command_async(",
    "execute_status_async(",
    "spawn_owned_async(",
];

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

fn collect_all_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if path.file_name().is_some_and(|name| name == "target") {
                continue;
            }
            collect_all_rs_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Strip line comments, nested block comments, and raw string literals
/// (`r"..."`, `r#"..."#`, `br#"..."#`) while preserving normal `"..."` string
/// literals and line numbers so constructor arguments like `Command::new("git")`
/// remain visible while embedded guard test fixtures in raw strings do not.
fn strip_comments_and_raw_strings(source: &str) -> String {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0usize;
    while i < len {
        // Line comment
        if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            while i < len && bytes[i] != b'\n' {
                out.push(' ');
                i += 1;
            }
            continue;
        }
        // Nested block comment
        if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            let mut depth = 1usize;
            out.push_str("  ");
            i += 2;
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
            continue;
        }
        // Raw string literal: r"...", r#"..."#, br"...", br#"..."#
        let prev_ident = i > 0 && is_ident_byte(bytes[i - 1]);
        if !prev_ident
            && (bytes[i] == b'r' || (bytes[i] == b'b' && i + 1 < len && bytes[i + 1] == b'r'))
        {
            let r_pos = if bytes[i] == b'b' { i + 1 } else { i };
            let mut j = r_pos + 1;
            let mut hashes = 0usize;
            while j < len && bytes[j] == b'#' {
                hashes += 1;
                j += 1;
            }
            if j < len && bytes[j] == b'"' {
                for _ in i..=j {
                    out.push(' ');
                }
                i = j + 1;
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
                            i = k;
                            break;
                        }
                    }
                    out.push(if bytes[i] == b'\n' { '\n' } else { ' ' });
                    i += 1;
                }
                continue;
            }
        }
        // Normal quoted string: copy verbatim so `"git"` stays intact without
        // letting `//` inside a string start a comment.
        if bytes[i] == b'"' {
            out.push('"');
            i += 1;
            while i < len {
                let ch = source[i..].chars().next().unwrap();
                out.push(ch);
                i += ch.len_utf8();
                if ch == '\\' && i < len {
                    let esc = source[i..].chars().next().unwrap();
                    out.push(esc);
                    i += esc.len_utf8();
                } else if ch == '"' {
                    break;
                }
            }
            continue;
        }
        let ch = source[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_spawned_command_window(lines: &[&str], idx: usize) -> bool {
    let start = idx.saturating_sub(2);
    let end = (idx + 14).min(lines.len());
    for (offset, line) in lines[start..end].iter().enumerate() {
        let abs = start + offset;
        if abs > idx {
            let trimmed = line.trim_start();
            if *line == "}" || trimmed.starts_with("fn ") || trimmed.starts_with("async fn ") {
                break;
            }
        }
        if SPAWN_MARKERS.iter().any(|marker| line.contains(marker)) {
            return true;
        }
    }
    false
}

/// Count raw `git`, `tar`, and spawned `rustup` launches across the entire
/// file (including `#[cfg(test)]`, `*_tests.rs`, `tests.rs`, and `tests/**`),
/// respecting owning tool manifest boundaries and preserving inert non-spawned
/// `Command::new("rustup")` env-inspection fixtures (soldr#5728).
fn count_test_raw_tool_launches(rel_path: &str, source: &str) -> usize {
    let cleaned = strip_comments_and_raw_strings(source);
    let lines: Vec<&str> = cleaned.lines().collect();
    let mut total = 0usize;
    for (idx, line) in lines.iter().enumerate() {
        for arg0 in command_constructor_first_args(line) {
            let Some(lit) = unquote_string_literal(arg0) else {
                continue;
            };
            let base = basename_lower(lit);
            match base.as_str() {
                "git" | "git.exe" if !rel_path.starts_with(GIT_TOOL_OWNER_PREFIX) => {
                    total += 1;
                }
                "tar" | "tar.exe" if !rel_path.starts_with(ARCHIVE_TOOL_OWNER_PREFIX) => {
                    total += 1;
                }
                "rustup" | "rustup.exe"
                    if !rel_path.starts_with(RUSTUP_TOOL_OWNER_PREFIX)
                        && is_spawned_command_window(&lines, idx) =>
                {
                    total += 1;
                }
                _ => {}
            }
        }
    }
    total
}

/// Return 1-indexed line numbers where production code (outside `#[cfg(test)]`)
/// references `tools::git::fixture` / `git::fixture` / `git_fixture` (soldr#5728).
fn find_production_git_fixture_imports(source: &str) -> Vec<usize> {
    let prod = crate::cfg_test_strip::strip_cfg_test_items(source);
    let cleaned = strip_comments_and_raw_strings(&prod);
    let mut hits = Vec::new();
    for (idx, line) in cleaned.lines().enumerate() {
        if line.contains("tools::git::fixture")
            || line.contains("git::fixture")
            || line.contains("git_fixture")
        {
            hits.push(idx + 1);
        }
    }
    hits
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RawRegisteredToolViolation {
    rel_path: String,
    line: usize,
    executable: String,
    tool_id: String,
    owner_module: String,
}

impl RawRegisteredToolViolation {
    fn format_diagnostic(&self) -> String {
        format!(
            "  {}:{}: raw `{}` launch outside declared owner `{}` (registered tool `{}`; route through its typed manifest)",
            self.rel_path, self.line, self.executable, self.owner_module, self.tool_id
        )
    }
}

/// Find every production `Command::new` / `ManagedCommand::new` /
/// `CommandSpec::new` invoking ANY registered `forbidden_fixed_tool` alias
/// outside that tool's declared owners in `tools/registry.json` (soldr#5716).
fn find_raw_registered_tool_launches(
    rel_path: &str,
    source: &str,
    reg: &ToolRegistry,
) -> Vec<RawRegisteredToolViolation> {
    let prod = crate::cfg_test_strip::strip_cfg_test_items(source);
    let cleaned = strip_comments_and_raw_strings(&prod);
    let mut hits = Vec::new();
    for (idx, line) in cleaned.lines().enumerate() {
        let code = line.split("//").next().unwrap_or("");
        for arg0 in command_constructor_first_args(code) {
            let Some(lit) = unquote_string_literal(arg0) else {
                continue;
            };
            let base = basename_lower(lit);
            let entry = find_tool_by_executable(reg, &base);
            if entry.is_some_and(|tool| tool.owns_source_path(rel_path)) {
                continue;
            }
            hits.push(RawRegisteredToolViolation {
                rel_path: rel_path.to_owned(),
                line: idx + 1,
                executable: lit.to_owned(),
                tool_id: entry.map_or_else(|| "unregistered".into(), |tool| tool.id.clone()),
                owner_module: entry.map_or_else(
                    || "register a typed manifest".into(),
                    |tool| tool.owner_module.clone(),
                ),
            });
        }
    }
    hits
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

    let reg = registry();
    let mut actual_indirect = BTreeMap::new();
    let mut actual_raw_tools = BTreeMap::new();
    let mut raw_tool_details = Vec::new();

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
        let tool_hits = find_raw_registered_tool_launches(&rel, &body, reg);
        if !tool_hits.is_empty() {
            actual_raw_tools.insert(rel, tool_hits.len());
            raw_tool_details.extend(tool_hits.into_iter().map(|h| h.format_diagnostic()));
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

    let tool_baseline: BTreeMap<&str, usize> = RAW_REGISTERED_TOOL_LAUNCH_BASELINE
        .iter()
        .copied()
        .collect();
    let tool_outcome = evaluate_ratchet(
        &actual_raw_tools,
        &tool_baseline,
        "raw registered fixed-tool launch",
    );
    assert!(
        tool_outcome.exceeded.is_empty(),
        "Raw registered fixed-tool launch outside declared owner exceeded baseline \
         (soldr#5512, soldr#5521, soldr#5716):\n{}\n\nDetailed sites:\n{}\n\n\
         Route every registered fixed tool through its declared typed manifest in \
         `crates/soldr-core/src/core/tools/registry.json`.",
        tool_outcome.exceeded.join("\n"),
        raw_tool_details.join("\n")
    );
    assert!(
        tool_outcome.stale.is_empty(),
        "Raw registered fixed-tool launch ratchet has stale baseline entries (soldr#5716):\n{}\n\n\
         Lower or remove entries in `RAW_REGISTERED_TOOL_LAUNCH_BASELINE` in \
         `crates/soldr-cli/tests/guards/indirect_launch_guard.rs`.",
        tool_outcome.stale.join("\n")
    );
}

#[test]
fn red_to_green_detects_shell_aliases_absolute_paths_python_c_and_raw_registered_tools() {
    let reg = registry();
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

    // RED: smuggling any registered fixed tool outside its declared owner fails.
    let bad_tools = r#"
        fn raw_tools() {
            let _ = Command::new("git");
            let _ = ManagedCommand::new("git.exe", ChildEnvPolicy::Probe);
            let _ = CommandSpec::new("/usr/bin/git");
            let _ = Command::new("docker");
            let _ = ManagedCommand::new("zstd", ChildEnvPolicy::Probe);
            let _ = Command::new("uv");
            let _ = Command::new("tailscale");
            let _ = Command::new("btrfs");
            let _ = Command::new("xcrun");
            let _ = Command::new("tasklist.exe");
            let _ = Command::new("chmod");
            let _ = Command::new("unregistered-launcher");
            let _ = Command::new("rustc");
        }
    "#;
    let hits = find_raw_registered_tool_launches("crates/soldr-cli/src/sample.rs", bad_tools, reg);
    assert_eq!(hits.len(), 13, "expected 13 raw tool hits, got: {hits:?}");
    for expected_id in [
        "git",
        "docker",
        "zstd",
        "uv",
        "tailscale",
        "btrfs",
        "xcrun",
        "tasklist",
        "chmod",
        "unregistered",
        "rustc",
    ] {
        assert!(
            hits.iter().any(|h| h.tool_id == expected_id),
            "expected tool `{expected_id}` in hits: {hits:?}"
        );
    }

    // GREEN: inside each tool's declared owner, its own binary is permitted.
    assert!(find_raw_registered_tool_launches(
        "crates/soldr-core/src/core/tools/git/manifest.rs",
        r#"fn ok() { let _ = ManagedCommand::new("git", ChildEnvPolicy::Probe); }"#,
        reg
    )
    .is_empty());
    assert!(find_raw_registered_tool_launches(
        "crates/soldr-cache/src/cache_lib/tools/archive/manifest.rs",
        r#"fn ok() { let _ = ManagedCommand::new("zstd", ChildEnvPolicy::Probe); }"#,
        reg
    )
    .is_empty());
    assert!(find_raw_registered_tool_launches(
        "crates/soldr-platform/src/platform/ops/process.rs",
        r#"fn ok() { let _ = Command::new("tasklist"); }"#,
        reg
    )
    .is_empty());
}

#[test]
fn ignores_comments_inert_text_dynamic_programs_and_cfg_test() {
    let reg = registry();
    let clean = r#"
        // Command::new("sh") Command::new("git") Command::new("docker")
        fn clean() {
            let _msg = "sh -c echo && git status && docker ps";
            let _ = Command::new(resolved_python).args(["script.py"]);
            let _ = ManagedCommand::new(user_program, ChildEnvPolicy::Probe);
        }
        #[cfg(test)]
        mod tests {
            fn t() {
                let _ = Command::new("sh").args(["-c", "true"]);
                let _ = Command::new("git").args(["status"]);
                let _ = Command::new("docker").args(["ps"]);
            }
        }
    "#;
    assert_eq!(count_indirect_launches(clean), 0);
    assert!(
        find_raw_registered_tool_launches("crates/soldr-cli/src/sample.rs", clean, reg).is_empty()
    );
}

#[test]
fn test_scope_raw_git_tar_and_spawned_rustup_obey_zero_slack_ratchet() {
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
        for sub in ["src", "tests"] {
            let dir = entry.path().join(sub);
            if dir.is_dir() {
                collect_all_rs_files(&dir, &mut files);
            }
        }
    }
    assert!(
        files.len() >= 100,
        "walker found only {} Rust files; not reaching workspace tests",
        files.len()
    );

    let mut actual = BTreeMap::new();
    for path in files {
        let rel = path
            .strip_prefix(&root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let Ok(body) = std::fs::read_to_string(&path) else {
            continue;
        };
        let count = count_test_raw_tool_launches(&rel, &body);
        if count > 0 {
            actual.insert(rel, count);
        }
    }

    let baseline: BTreeMap<&str, usize> = TEST_RAW_TOOL_LAUNCH_BASELINE.iter().copied().collect();
    let outcome = evaluate_ratchet(
        &actual,
        &baseline,
        "test-scope raw `git`/`tar`/spawned-`rustup` launch",
    );
    assert!(
        outcome.exceeded.is_empty(),
        "Test-scope raw tool launch ratchet exceeded (soldr#5728):\n{}\n\n\
         Use `soldr_core::core::tools::git::fixture::Fixture` / `Git`, \
         `soldr_cache::cache_lib::tools::archive::TarTool`, or \
         `soldr_core::core::tools::rustup::Rustup` instead of raw Command::new spawns.",
        outcome.exceeded.join("\n")
    );
    assert!(
        outcome.stale.is_empty(),
        "Test-scope raw tool launch ratchet has stale baseline entries (soldr#5728):\n{}",
        outcome.stale.join("\n")
    );
}

#[test]
fn production_code_never_imports_git_fixture() {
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

    let mut violations = Vec::new();
    for path in files {
        let rel = path
            .strip_prefix(&root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        if rel.starts_with(GIT_TOOL_OWNER_PREFIX) {
            continue;
        }
        let Ok(body) = std::fs::read_to_string(&path) else {
            continue;
        };
        for lineno in find_production_git_fixture_imports(&body) {
            violations.push(format!(
                "  {rel}:{lineno}: production code must never import `tools::git::fixture` (test-only helper)"
            ));
        }
    }

    assert!(
        violations.is_empty(),
        "Production import of `tools::git::fixture` detected (soldr#5728):\n{}",
        violations.join("\n")
    );
}

#[test]
fn red_to_green_test_scope_and_git_fixture_import_guards() {
    // RED: raw git, raw tar, and spawned raw rustup in test modules fail.
    let bad_test = r#"
        #[cfg(test)]
        mod tests {
            fn raw_helpers() {
                let _ = Command::new("git").args(["init"]).status();
                let _ = ManagedCommand::new("git", ChildEnvPolicy::Probe);
                let _ = std::process::Command::new("tar").args(["-czf", "a.tgz", "d"]).output();
                let _ = Command::new("rustup").args(["which", "rustc"]).output();
            }
        }
    "#;
    assert_eq!(
        count_test_raw_tool_launches("crates/soldr-cli/src/sample_tests.rs", bad_test),
        4
    );

    // GREEN: typed Fixture usage and inert non-spawned Command::new("rustup")
    // env-inspection fixtures pass with 0 violations.
    let good_test = r#"
        #[cfg(test)]
        mod tests {
            async fn typed_and_inert(dir: &Path) {
                Fixture(dir).init().await;
                let mut cmd = std::process::Command::new("rustup");
                apply_implicit_toolchain_homes(&mut cmd);
                let _ = cmd.get_envs().count();
            }
        }
    "#;
    assert_eq!(
        count_test_raw_tool_launches("crates/soldr-cli/src/sample_tests.rs", good_test),
        0
    );

    // RED: production import of tools::git::fixture fails.
    let bad_prod = r#"
        use soldr_core::core::tools::git::fixture::Fixture;
        pub fn ship_it() {}
    "#;
    assert_eq!(find_production_git_fixture_imports(bad_prod), vec![2]);

    // GREEN: #[cfg(test)] import of tools::git::fixture passes.
    let good_prod = r#"
        pub fn ship_it() {}
        #[cfg(test)]
        pub use soldr_core::core::tools::git::fixture as git_fixture;
    "#;
    assert!(find_production_git_fixture_imports(good_prod).is_empty());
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
