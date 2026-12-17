//! Regression guard for soldr#4688 (RUST-036, soldr#4694) & soldr#5134:
//!
//! Startup ordering is now enforced at compile time by the
//! `BoundDaemonEndpoints<'g>` typestate (`RootOwnershipGuard::bind_endpoints`
//! synchronously claims the control endpoint and binds the SESSION listener,
//! and `publish_broker_route_claim` requires `&BoundDaemonEndpoints<'_>`).
//!
//! This guard verifies two remaining structural boundaries:
//! 1. `server_runtime.rs` uses the `BoundDaemonEndpoints` typestate entry point
//!    (`bind_endpoints(` + `publish_broker_route_claim(`) and never calls the
//!    test-only `publish_broker_route_claim_for_test` bypass.
//! 2. Across production source in `crates/soldr-daemon/src/`,
//!    `create_initial_owner_only_windows_pipe` appears *only* inside synchronous
//!    `fn claim_control_endpoint` (never inside an `async fn` or accept loop).

use std::fs;
use std::path::{Path, PathBuf};

use crate::common;

const INITIAL_PIPE_CREATOR: &str = "create_initial_owner_only_windows_pipe(";

fn strip_line_comment(line: &str) -> &str {
    match line.find("//") {
        Some(idx) => &line[..idx],
        None => line,
    }
}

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

fn check_windows_pipe_initial_instance_sites(files: &[(String, String)]) -> Result<(), String> {
    let mut violations = Vec::new();
    let mut found_in_claim_control_endpoint = false;

    for (label, raw_source) in files {
        let code = strip_all_line_comments(raw_source);
        let spans = function_spans(&code);
        let mut cursor = 0usize;
        while let Some(rel) = code[cursor..].find(INITIAL_PIPE_CREATOR) {
            let call_start = cursor + rel;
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
                        "  {label}:{line}: `claim_control_endpoint` must be synchronous"
                    ));
                }
                Some(span) => {
                    violations.push(format!(
                        "  {label}:{line}: {INITIAL_PIPE_CREATOR} appears inside `{}` instead of \
                         synchronous `claim_control_endpoint`",
                        span.name
                    ));
                }
                None => {
                    violations.push(format!(
                        "  {label}:{line}: {INITIAL_PIPE_CREATOR} appears outside `claim_control_endpoint`"
                    ));
                }
            }
            cursor = call_start + INITIAL_PIPE_CREATOR.len();
        }
    }

    if !found_in_claim_control_endpoint && violations.is_empty() {
        violations.push(format!(
            "  did not find {INITIAL_PIPE_CREATOR} inside synchronous `claim_control_endpoint`"
        ));
    }

    if violations.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "soldr#4688: initial Windows control named-pipe instance must be created only \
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

#[test]
fn daemon_startup_uses_bound_endpoints_typestate() {
    let path = common::workspace_root().join("crates/soldr-daemon/src/daemon/server_runtime.rs");
    let Ok(raw) = fs::read_to_string(&path) else {
        return;
    };
    let code = strip_all_line_comments(&raw);
    assert!(
        code.contains("bind_endpoints("),
        "server_runtime.rs must construct BoundDaemonEndpoints via RootOwnershipGuard::bind_endpoints"
    );
    assert!(
        code.contains("publish_broker_route_claim("),
        "server_runtime.rs must publish route claim through the typestate-guarded publish_broker_route_claim"
    );
    assert!(
        !code.contains("publish_broker_route_claim_for_test("),
        "production server_runtime.rs must never call publish_broker_route_claim_for_test"
    );
    for crate_src in ["crates/soldr-daemon/src", "crates/soldr-cli/src"] {
        let dir = common::workspace_root().join(crate_src);
        if !dir.is_dir() {
            continue;
        }
        let mut prod_files = Vec::new();
        collect_daemon_production_rs(&dir, &mut prod_files);
        for file in prod_files {
            if file.ends_with("backend_handle_adoption.rs") {
                continue;
            }
            let Ok(text) = fs::read_to_string(&file) else {
                continue;
            };
            let stripped = strip_all_line_comments(&text);
            assert!(
                !stripped.contains("publish_broker_route_claim_for_test("),
                "production file {} must never call publish_broker_route_claim_for_test",
                file.display()
            );
        }
    }
}

#[test]
fn initial_windows_control_pipe_instance_is_created_only_in_claim_control_endpoint() {
    let daemon_src = common::workspace_root().join("crates/soldr-daemon/src");
    if !daemon_src.is_dir() {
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
    if let Err(message) = check_windows_pipe_initial_instance_sites(&files) {
        panic!("{message}");
    }
}
