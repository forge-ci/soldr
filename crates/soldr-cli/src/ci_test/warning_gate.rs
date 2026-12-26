//! Strict zero-warning stage stderr gate for `soldr ci-test` (soldr#5437).
//!
//! Promotes non-lint Cargo/tool/Soldr warnings (unused `[patch.crates-io]`,
//! deprecated manifest keys, `cargo::*` default-warn lints, ignored Nextest
//! flags, deprecated `DYLINT_DRIVER_PATH`, `soldr warning:` / `soldr: warning:`,
//! `cargo-deny` `unnecessary-skip`, and rustc future-incompat recursion
//! overflow) to hard stage failures while streaming child stderr live.

use std::io::{BufRead, BufReader, Write};
use std::process::ChildStderr;
use std::thread::JoinHandle;

/// One forbidden warning line observed on a `ci-test` stage's stderr.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ForbiddenWarning {
    pub(super) rule: &'static str,
    pub(super) line: String,
}

/// Live tee over a stage child's stderr: forwards every line verbatim to our
/// stderr immediately while scanning each line for forbidden warnings.
pub(super) struct StderrTap {
    handle: Option<JoinHandle<Vec<ForbiddenWarning>>>,
}

impl StderrTap {
    pub(super) fn attach(stderr: Option<ChildStderr>) -> Self {
        let Some(stderr) = stderr else {
            return Self { handle: None };
        };
        let handle = std::thread::spawn(move || drain_and_scan(stderr));
        Self {
            handle: Some(handle),
        }
    }

    pub(super) fn finish(mut self) -> Vec<ForbiddenWarning> {
        self.handle
            .take()
            .and_then(|handle| {
                crate::platform::wait::join_for(handle, crate::platform::wait::HELPER_JOIN).ok()
            })
            .unwrap_or_default()
    }
}

fn drain_and_scan(stderr: ChildStderr) -> Vec<ForbiddenWarning> {
    let mut reader = BufReader::new(stderr);
    let mut findings = Vec::new();
    let mut raw = Vec::new();
    let mut parent = std::io::stderr();
    loop {
        raw.clear();
        match reader.read_until(b'\n', &mut raw) {
            Ok(0) => break,
            Ok(_) => {
                let _ = parent.write_all(&raw);
                let _ = parent.flush();
                let text = String::from_utf8_lossy(&raw);
                if let Some(finding) = detect_forbidden_warning(&text) {
                    findings.push(finding);
                }
            }
            Err(_) => break,
        }
    }
    findings
}

/// Scan a multi-line text buffer and return every forbidden warning line.
#[cfg(test)]
pub(super) fn scan_text(text: &str) -> Vec<ForbiddenWarning> {
    text.lines().filter_map(detect_forbidden_warning).collect()
}

/// Match one stderr line (ANSI escapes and leading soldr elapsed timestamps
/// stripped) against every forbidden warning class from soldr#5437.
pub(super) fn detect_forbidden_warning(raw_line: &str) -> Option<ForbiddenWarning> {
    let stripped = strip_ansi(raw_line);
    let trimmed = strip_leading_timestamps(stripped.trim());
    if trimmed.is_empty() {
        return None;
    }
    let rule = match_forbidden_rule(trimmed)?;
    Some(ForbiddenWarning {
        rule,
        line: trimmed.to_string(),
    })
}

fn match_forbidden_rule(line: &str) -> Option<&'static str> {
    if line.contains("warning: patch ") && line.contains(" was not used in the crate graph") {
        return Some("unused-cargo-patch");
    }
    if line.contains("warning: Cargo.toml:") {
        return Some("deprecated-manifest-key");
    }
    if line.contains("warning: unused dependency") {
        return Some("unused-dependency");
    }
    if line.contains("is redundant with ") && line.contains("package.repository") {
        return Some("redundant-homepage");
    }
    if line.contains("= note:") && line.contains("`cargo::") && line.contains("is set to `warn`") {
        return Some("cargo-manifest-lint");
    }
    if line.contains("warning: ignoring --test-threads") {
        return Some("nextest-ignoring-test-threads");
    }
    if line.contains("DYLINT_DRIVER_PATH") && line.contains("is deprecated") {
        return Some("dylint-driver-path-deprecated");
    }
    if line.starts_with("soldr warning:")
        || line.starts_with("soldr: warning:")
        || line.starts_with("soldr: WARNING:")
    {
        return Some("soldr-warning");
    }
    if line.contains("warning[unnecessary-skip]") {
        return Some("cargo-deny-unnecessary-skip");
    }
    if line.contains("warning: overflow evaluating the requirement") {
        return Some("future-incompat-recursion-overflow");
    }
    None
}

/// Turn an otherwise-passing stage red when its stderr contained forbidden
/// warnings, reporting every offending line.
pub(super) fn enforce_stage_warnings(
    stage_name: &str,
    exit_code: i32,
    warnings: &[ForbiddenWarning],
) -> i32 {
    if warnings.is_empty() {
        return exit_code;
    }
    eprintln!(
        "soldr ci-test: stage `{stage_name}` emitted {} forbidden warning(s) (soldr#5437):",
        warnings.len()
    );
    for finding in warnings {
        eprintln!("  [{}] {}", finding.rule, finding.line);
    }
    if exit_code == 0 {
        1
    } else {
        exit_code
    }
}

/// Strip ANSI CSI (`ESC [ ... <final>`) escape sequences so colored Cargo /
/// cargo-deny / rustc diagnostics match plain text patterns reliably.
fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut bytes = input.bytes().peekable();
    while let Some(b) = bytes.next() {
        if b == 0x1b && bytes.peek() == Some(&b'[') {
            bytes.next();
            for next in bytes.by_ref() {
                if (0x40..=0x7e).contains(&next) {
                    break;
                }
            }
            continue;
        }
        out.push(b as char);
    }
    out
}

/// Strip leading `soldr` elapsed-time prefix tokens like `125.83 ` or
/// `1.33 0.02 ` so nested-stage warnings match identically to direct lines.
fn strip_leading_timestamps(mut line: &str) -> &str {
    loop {
        let trimmed = line.trim_start();
        let Some((token, rest)) = trimmed.split_once(char::is_whitespace) else {
            return trimmed;
        };
        if is_elapsed_timestamp(token) {
            line = rest;
        } else {
            return trimmed;
        }
    }
}

fn is_elapsed_timestamp(token: &str) -> bool {
    let Some((whole, frac)) = token.split_once('.') else {
        return false;
    };
    !whole.is_empty()
        && !frac.is_empty()
        && whole.bytes().all(|b| b.is_ascii_digit())
        && frac.bytes().all(|b| b.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_output_passes_warning_gate() {
        let sample = "\
   Compiling soldr-core v0.9.70
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 1.23s
soldr: daemon compile concurrency = 15 (from default)
bans ok
warning: 8 allowed warnings found
";
        let findings = scan_text(sample);
        assert!(findings.is_empty(), "unexpected findings: {findings:?}");
        assert_eq!(enforce_stage_warnings("clippy", 0, &findings), 0);
    }

    #[test]
    fn every_forbidden_warning_pattern_is_detected_and_fails_stage() {
        let cases = [
            (
                "unused-cargo-patch",
                "warning: patch `notify v7.0.0 (/repo/_vender/notify)` was not used in the crate graph",
            ),
            (
                "deprecated-manifest-key",
                "warning: Cargo.toml: `edition` is set on library `soldr_dylints` which is deprecated",
            ),
            (
                "deprecated-manifest-key",
                "warning: Cargo.toml: unused manifest key: lib.plugin",
            ),
            (
                "unused-dependency",
                "\x1b[1m\x1b[33mwarning\x1b[0m\x1b[1m: unused dependency `serde_json`\x1b[0m",
            ),
            (
                "redundant-homepage",
                "\x1b[1m\x1b[33mwarning\x1b[0m: `package.homepage` is redundant with `package.repository`",
            ),
            (
                "cargo-manifest-lint",
                "  125.63   124.32    = note: `cargo::unused_dependencies` is set to `warn` by default",
            ),
            (
                "nextest-ignoring-test-threads",
                "warning: ignoring --test-threads because --no-run was specified",
            ),
            (
                "dylint-driver-path-deprecated",
                "Warning: `DYLINT_DRIVER_PATH` is deprecated; set `DYLINT_HOME` to relocate the drivers directory to `$DYLINT_HOME/drivers`",
            ),
            (
                "dylint-driver-path-deprecated",
                "Warning: 'DYLINT_DRIVER_PATH' is deprecated",
            ),
            (
                "soldr-warning",
                "soldr warning: this build will use 15 concurrent compiles (from default), not the 7 you asked for (from default).",
            ),
            (
                "soldr-warning",
                "  125.83 soldr: warning: last-session-stats.json not written for session 9dab: daemon reachable, but BuildSessionEnd returned no compile stats",
            ),
            (
                "soldr-warning",
                "soldr: warning: `soldr lint ci` is deprecated; run `soldr lint` instead",
            ),
            (
                "cargo-deny-unnecessary-skip",
                "warning[unnecessary-skip]: skip 'windows' applied to a crate with only one version",
            ),
            (
                "future-incompat-recursion-overflow",
                "\x1b[1m\x1b[33mwarning\x1b[0m\x1b[1m: overflow evaluating the requirement `{async block}: std::marker::Send`\x1b[0m",
            ),
        ];

        for (expected_rule, line) in cases {
            let finding = detect_forbidden_warning(line)
                .unwrap_or_else(|| panic!("expected rule `{expected_rule}` for line: {line}"));
            assert_eq!(finding.rule, expected_rule, "line: {line}");
            assert_eq!(
                enforce_stage_warnings("test-stage", 0, &[finding]),
                1,
                "forbidden warning must promote exit 0 to exit 1"
            );
        }
    }

    #[test]
    fn non_zero_exit_code_is_preserved_when_warnings_also_fire() {
        let finding =
            detect_forbidden_warning("warning: ignoring --test-threads").expect("matched");
        assert_eq!(
            enforce_stage_warnings("nextest-compile", 73, &[finding]),
            73
        );
    }
}
