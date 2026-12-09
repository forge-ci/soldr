//! Regression guard for soldr#4688 (RUST-036, soldr#4694): the daemon must
//! claim its control endpoint and bind its session listener *before*
//! publishing the broker route claim, and the first Windows owner-only named
//! pipe instance (`create_owner_only_windows_pipe(..., true)`) must be created
//! only inside synchronous `claim_control_endpoint`.
//!
//! ## What went wrong in soldr#4688
//!
//! On Windows, the daemon previously published `broker-route-claim` before the
//! control named-pipe accept task had executed `create_owner_only_windows_pipe
//! (&pipe_name, true)`. A client that read the freshly published route claim
//! and immediately dialed the control pipe hit `ERROR_FILE_NOT_FOUND` ->
//! `ClientError::NotRunning`, failing readiness negotiation.
//!
//! ## Why a source-order lint
//!
//! Following `build_session_order_lint.rs`, the fix is a startup-ordering
//! invariant across `server_runtime.rs` and `server_accept.rs`:
//!
//! 1. In `crates/soldr-daemon/src/daemon/server_runtime.rs`, both
//!    `claim_control_endpoint(` and `resolve_session_listener(` must precede
//!    `publish_broker_route_claim(`.
//! 2. Across production source in `crates/soldr-daemon/src/`,
//!    `create_owner_only_windows_pipe(..., true)` may appear *only* inside the
//!    synchronous `fn claim_control_endpoint` (never inside an `async fn` or
//!    spawned accept loop).

use std::fs;
use std::path::{Path, PathBuf};

use crate::common;

const ROUTE_CLAIM_NEEDLE: &str = "publish_broker_route_claim(";
const REQUIRED_PRE_CLAIM_STEPS: &[(&str, &str)] = &[
    ("claim_control_endpoint(", "control-endpoint claim"),
    ("resolve_session_listener(", "session-listener bind"),
];
const PIPE_CREATOR: &str = "create_owner_only_windows_pipe(";

fn strip_line_comment(line: &str) -> &str {
    match line.find("//") {
        Some(idx) => &line[..idx],
        None => line,
    }
}

/// First 1-based line number whose non-comment code contains `needle`.
fn code_line_of(text: &str, needle: &str) -> Option<usize> {
    text.lines()
        .position(|line| strip_line_comment(line).contains(needle))
        .map(|idx| idx + 1)
}

fn check_startup_order(text: &str, label: &str) -> Result<(), String> {
    let claim_line = code_line_of(text, ROUTE_CLAIM_NEEDLE).ok_or_else(|| {
        format!(
            "{label}: could not find route claim publication ({ROUTE_CLAIM_NEEDLE:?}). \
             If renamed, update ROUTE_CLAIM_NEEDLE in {}.",
            file!(),
        )
    })?;

    let mut violations = Vec::new();
    for (needle, description) in REQUIRED_PRE_CLAIM_STEPS {
        match code_line_of(text, needle) {
            Some(step_line) if step_line > claim_line => {
                violations.push(format!(
                    "  {description} (line {step_line}) runs AFTER {ROUTE_CLAIM_NEEDLE} \
                     (line {claim_line})"
                ));
            }
            Some(_) => {}
            None => {
                violations.push(format!(
                    "  {description}: needle {needle:?} no longer appears in {label}"
                ));
            }
        }
    }

    if violations.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "soldr#4688: daemon endpoints must be claimed/bound before publishing the \
             broker route claim.\nIn {label}:\n{}",
            violations.join("\n"),
        ))
    }
}

#[derive(Debug)]
struct FnSpan {
    name: String,
    is_async: bool,
    start: usize,
    end: usize,
}

fn matching_delimiter(source: &str, open: usize, open_byte: u8, close_byte: u8) -> Option<usize> {
    let mut depth = 0usize;
    for (offset, byte) in source[open..].bytes().enumerate() {
        if byte == open_byte {
            depth += 1;
        } else if byte == close_byte {
            depth = depth.checked_sub(1)?;
            if depth == 0 {
                return Some(open + offset);
            }
        }
    }
    None
}

/// Strip `//` line comments while preserving line breaks so offsets and line
/// numbers remain aligned with the original source.
fn strip_all_line_comments(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    for line in source.split_inclusive('\n') {
        let has_newline = line.ends_with('\n');
        let trimmed = line.strip_suffix('\n').unwrap_or(line);
        out.push_str(strip_line_comment(trimmed));
        if has_newline {
            out.push('\n');
        }
    }
    out
}

fn function_spans(code: &str) -> Vec<FnSpan> {
    let mut spans = Vec::new();
    let mut cursor = 0usize;
    while let Some(rel) = code[cursor..].find("fn ") {
        let fn_start = cursor + rel;
        let prev_ok = fn_start == 0
            || !code.as_bytes()[fn_start - 1].is_ascii_alphanumeric()
                && code.as_bytes()[fn_start - 1] != b'_';
        let after_fn = fn_start + 3;
        if !prev_ok {
            cursor = after_fn;
            continue;
        }
        let Some(name) = code[after_fn..]
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .next()
            .filter(|name| !name.is_empty())
        else {
            cursor = after_fn;
            continue;
        };
        let line_start = code[..fn_start].rfind('\n').map_or(0, |idx| idx + 1);
        let prefix = code[line_start..fn_start].trim();
        let is_async = prefix.split_whitespace().any(|tok| tok == "async");
        let Some(open_rel) = code[after_fn..].find('{') else {
            break;
        };
        let open = after_fn + open_rel;
        let Some(close) = matching_delimiter(code, open, b'{', b'}') else {
            break;
        };
        spans.push(FnSpan {
            name: name.to_owned(),
            is_async,
            start: fn_start,
            end: close + 1,
        });
        cursor = close + 1;
    }
    spans
}

fn line_number_at(text: &str, byte_offset: usize) -> usize {
    text[..byte_offset]
        .bytes()
        .filter(|byte| *byte == b'\n')
        .count()
        + 1
}

/// True when the second argument of `create_owner_only_windows_pipe(a, b)` is
/// the literal `true`.
fn is_first_instance_pipe_call(args: &str) -> bool {
    let Some((_, second)) = args.split_once(',') else {
        return false;
    };
    second.trim().trim_end_matches(',').trim() == "true"
}

fn check_windows_pipe_first_instance_sites(files: &[(String, String)]) -> Result<(), String> {
    let mut violations = Vec::new();
    let mut found_in_claim_control_endpoint = false;

    for (label, raw_source) in files {
        let code = strip_all_line_comments(raw_source);
        let spans = function_spans(&code);
        let mut cursor = 0usize;
        while let Some(rel) = code[cursor..].find(PIPE_CREATOR) {
            let call_start = cursor + rel;
            let open_paren = call_start + PIPE_CREATOR.len() - 1;
            let Some(close_paren) = matching_delimiter(&code, open_paren, b'(', b')') else {
                cursor = open_paren + 1;
                continue;
            };
            let args = &code[open_paren + 1..close_paren];
            if is_first_instance_pipe_call(args) {
                let line = line_number_at(&code, call_start);
                let enclosing = spans
                    .iter()
                    .find(|span| span.start <= call_start && call_start < span.end);
                match enclosing {
                    Some(span) if span.name == "claim_control_endpoint" && !span.is_async => {
                        found_in_claim_control_endpoint = true;
                    }
                    Some(span) if span.name == "claim_control_endpoint" && span.is_async => {
                        violations.push(format!(
                            "  {label}:{line}: `claim_control_endpoint` must be synchronous \
                             (found `async fn` calling create_owner_only_windows_pipe(..., true))"
                        ));
                    }
                    Some(span) => {
                        violations.push(format!(
                            "  {label}:{line}: create_owner_only_windows_pipe(..., true) \
                             appears inside `{}` instead of synchronous `claim_control_endpoint`",
                            span.name
                        ));
                    }
                    None => {
                        violations.push(format!(
                            "  {label}:{line}: create_owner_only_windows_pipe(..., true) \
                             appears outside `claim_control_endpoint`"
                        ));
                    }
                }
            }
            cursor = close_paren + 1;
        }
    }

    if !found_in_claim_control_endpoint && violations.is_empty() {
        violations.push(
            "  did not find create_owner_only_windows_pipe(..., true) inside synchronous \
             `claim_control_endpoint`"
                .to_owned(),
        );
    }

    if violations.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "soldr#4688: first Windows control named-pipe instance must be created only \
             inside synchronous `claim_control_endpoint` before route publication:\n{}",
            violations.join("\n"),
        ))
    }
}

fn collect_daemon_production_rs(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if path.is_dir() {
            if name_str == "tests" {
                continue;
            }
            collect_daemon_production_rs(&path, out);
        } else if name_str.ends_with(".rs") && !name_str.ends_with("_tests.rs") {
            out.push(path);
        }
    }
}

fn read_daemon_source(relative: &str) -> Option<(PathBuf, String)> {
    let path = common::workspace_root()
        .join("crates")
        .join("soldr-daemon")
        .join("src")
        .join(relative);
    match fs::read_to_string(&path) {
        Ok(text) => Some((path, text)),
        Err(_) => {
            eprintln!(
                "daemon_startup_order_lint: skipping — {} is not present, so this \
                 run is executing a pre-built test archive away from the source \
                 tree. The lint enforces on the Lint lane and locally.",
                path.display(),
            );
            None
        }
    }
}

#[test]
fn daemon_claims_endpoints_before_publishing_broker_route_claim() {
    let Some((path, text)) = read_daemon_source("daemon/server_runtime.rs") else {
        return;
    };
    let label = path.display().to_string();
    if let Err(message) = check_startup_order(&text, &label) {
        panic!("{message}");
    }
}

#[test]
fn first_windows_control_pipe_instance_is_created_only_in_claim_control_endpoint() {
    let daemon_src = common::workspace_root()
        .join("crates")
        .join("soldr-daemon")
        .join("src");
    if !daemon_src.is_dir() {
        eprintln!(
            "daemon_startup_order_lint: skipping — {} is not present (pre-built test archive).",
            daemon_src.display(),
        );
        return;
    }

    let mut paths = Vec::new();
    collect_daemon_production_rs(&daemon_src, &mut paths);
    paths.sort();

    let files: Vec<(String, String)> = paths
        .into_iter()
        .filter_map(|path| {
            let text = fs::read_to_string(&path).ok()?;
            Some((path.display().to_string(), text))
        })
        .collect();

    if let Err(message) = check_windows_pipe_first_instance_sites(&files) {
        panic!("{message}");
    }
}

#[test]
fn guard_rejects_inverted_startup_order_and_misplaced_first_pipe_instance() {
    let broken_order = r#"
        async fn run_async_recording() {
            publish_broker_route_claim(&paths, &id)?;
            let control = claim_control_endpoint(&paths)?;
            let session = resolve_session_listener(&paths)?;
        }
    "#;
    let err = check_startup_order(broken_order, "synthetic/server_runtime.rs")
        .expect_err("route claim before endpoint claim must fail");
    assert!(err.contains("control-endpoint claim"));
    assert!(err.contains("session-listener bind"));

    let misplaced_pipe = vec![(
        "synthetic/server_accept.rs".to_owned(),
        r#"
        fn claim_control_endpoint() {
            create_owner_only_windows_pipe(&name, true)?;
        }
        async fn accept_windows_pipe_instance() {
            create_owner_only_windows_pipe(&name, true)?;
        }
        "#
        .to_owned(),
    )];
    let err = check_windows_pipe_first_instance_sites(&misplaced_pipe)
        .expect_err("first pipe instance outside claim_control_endpoint must fail");
    assert!(err.contains("accept_windows_pipe_instance"));

    let async_claim = vec![(
        "synthetic/server_accept.rs".to_owned(),
        r#"
        async fn claim_control_endpoint() {
            create_owner_only_windows_pipe(&name, true)?;
        }
        "#
        .to_owned(),
    )];
    let err = check_windows_pipe_first_instance_sites(&async_claim)
        .expect_err("async claim_control_endpoint must fail");
    assert!(err.contains("must be synchronous"));
}
