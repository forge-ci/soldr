//! Source guard banning per-site string-patching of `AliasError` messages
//! (soldr#3390).
//!
//! `target_alias::AliasError`'s `Display` is verb-neutral; callers render
//! surface-specific messages through `AliasError::render` or
//! `AliasError::into_soldr_error` with a `target_alias::TargetSurface`.
//!
//! Fails if any non-exempt file under `crates/` calls `.replace(` or
//! `.replacen(` with `"soldr build --target"` as its first argument
//! (whitespace-normalized so multiline calls are caught too).

use crate::common;

use std::path::{Path, PathBuf};

/// This guard's own module doc and comments name the banned literal for
/// explanatory purposes; it is exempted the same way `no_timed_test_guard.rs`
/// exempts itself.
const EXEMPT_PATHS: &[&str] = &["crates/soldr-cli/tests/guards/alias_error_surface_guard.rs"];

/// The banned first argument, with all whitespace removed. The haystack is
/// normalized the same way, so arbitrary line-wrapping between the method
/// name, the `(`, and the string literal cannot hide the pattern.
const BANNED_REPLACE: &str = "soldrbuild--target";

fn rust_sources(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            // `target/` holds generated code; it is not ours to police.
            if path.file_name().is_some_and(|name| name == "target") {
                continue;
            }
            rust_sources(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

/// True iff `body` contains `.replace(` or `.replacen(` whose first argument
/// is (whitespace-insensitively) the literal `"soldr build --target"`.
fn has_banned_reword(body: &str) -> bool {
    let normalized: String = body.chars().filter(|c| !c.is_whitespace()).collect();
    let replace_needle = format!(".replace(\"{BANNED_REPLACE}\"");
    let replacen_needle = format!(".replacen(\"{BANNED_REPLACE}\"");
    normalized.contains(&replace_needle) || normalized.contains(&replacen_needle)
}

#[test]
fn alias_error_reword_does_not_regrow() {
    let crates_dir = common::workspace_root().join("crates");
    let mut sources = Vec::new();
    rust_sources(&crates_dir, &mut sources);
    assert!(
        sources.len() > 100,
        "walker found only {} files; it is not reaching the workspace",
        sources.len()
    );

    let root = common::workspace_root();
    let mut offenders = Vec::new();
    for path in sources {
        let relative = path
            .strip_prefix(&root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        if EXEMPT_PATHS.contains(&relative.as_str()) {
            continue;
        }
        let Ok(body) = std::fs::read_to_string(&path) else {
            continue;
        };
        if has_banned_reword(&body) {
            offenders.push(relative);
        }
    }

    assert!(
        offenders.is_empty(),
        "found a per-site `.replace(\"soldr build --target\", ...)` / \
         `.replacen(\"soldr build --target\", ...)` rewording of an `AliasError` \
         message (soldr#3390) in:\n{}\n\n\
         Render the error through `AliasError::render(surface)` or \
         `AliasError::into_soldr_error(surface)` with the caller's own \
         `target_alias::TargetSurface` instead -- see `target_alias.rs`.",
        offenders.join("\n")
    );
}

#[test]
fn matcher_catches_both_call_shapes_and_ignores_prose() {
    assert!(has_banned_reword(
        "msg.replace(\"soldr build --target\", \"soldr wheel --target\")"
    ));
    assert!(has_banned_reword(
        "message.replacen(\n        \"soldr build --target\",\n        &verb,\n        1,\n    )"
    ));
    // Naming the blessed surface in prose or a message is fine.
    assert!(!has_banned_reword(
        "// `soldr build --target <T>` is the blessed surface"
    ));
    assert!(!has_banned_reword("format!(\"soldr build --target {t}\")"));
}
