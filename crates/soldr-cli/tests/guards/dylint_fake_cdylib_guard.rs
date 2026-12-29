//! Guard against fake plain-text Dylint `.so`/`.dylib`/`.dll` cdylib fixtures
//! in tests (`forge-ci/soldr#5798` Item #8, `soldr#5656`).
//!
//! `dylint_library_store_handoff::publish()`, uplift, freshness, and library
//! marker validation enforce `ValidatedDylintLibrary` (valid ELF/Mach-O/PE
//! container exporting `dylint_version`). Writing plain-text bytes (such as
//! copying `src/lib.rs` into `libone@nightly-*.so`) breaks CI after a full
//! compile cycle. Any test constructing a fake Dylint cdylib must use
//! `soldr_core::test_util::{synthetic_elf_cdylib, synthetic_macho_cdylib,
//! synthetic_pe_cdylib}` (or compile a real cdylib).

use std::fs;
use std::path::{Path, PathBuf};

use crate::common;

/// Paths exempt from fake-cdylib enforcement:
/// - This guard file itself (contains fixture strings in its unit tests).
/// - `dylint_library_store_seed_tests.rs`: creates an empty 0-byte sentinel
///   `libone@nightly-host.so` purely to test `candidate_names()` directory
///   filename parsing; the file is never opened or validated as a cdylib.
const EXEMPT_PATHS: &[&str] = &[
    "crates/soldr-cli/tests/guards/dylint_fake_cdylib_guard.rs",
    "crates/soldr-cli/src/dylint_library_store_seed_tests.rs",
];

const SYNTHETIC_CDYLIB_BUILDERS: &[&str] = &[
    "synthetic_elf_cdylib",
    "synthetic_macho_cdylib",
    "synthetic_pe_cdylib",
];

const CDYLIB_EXTENSIONS: &[&str] = &[".so", ".dylib", ".dll"];

#[derive(Debug, Clone, PartialEq, Eq)]
struct Violation {
    path: String,
    reason: String,
}

fn collect_test_sources(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    collect_rs_files(&root.join("crates/soldr-cli/tests"), false, &mut out);
    collect_rs_files(&root.join("crates/soldr-cli/src"), true, &mut out);
    out.sort();
    out
}

fn collect_rs_files(dir: &Path, test_filenames_only: bool, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if path.file_name().is_some_and(|name| name == "target") {
                continue;
            }
            collect_rs_files(&path, test_filenames_only, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            if test_filenames_only {
                let is_test_file = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.contains("test"));
                if !is_test_file {
                    continue;
                }
            }
            out.push(path);
        }
    }
}

fn strip_line_comments(source: &str) -> String {
    source
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn has_cdylib_extension(code: &str) -> bool {
    CDYLIB_EXTENSIONS.iter().any(|ext| code.contains(ext))
}

fn has_file_write_or_copy(code: &str) -> bool {
    code.contains("fs::write(")
        || code.contains("std::fs::write(")
        || code.contains("\ncp ")
        || code.contains(" cp ")
}

fn uses_validated_cdylib_builder_or_real_build(code: &str) -> bool {
    SYNTHETIC_CDYLIB_BUILDERS
        .iter()
        .any(|builder| code.contains(builder))
        || code.contains("--crate-type=cdylib")
        || code.contains("--crate-type cdylib")
}

/// Detect fake Dylint cdylib construction patterns that reach
/// `ValidatedDylintLibrary` validation without using synthetic ELF/Mach-O/PE
/// builders.
fn check_source(relative_path: &str, source: &str) -> Vec<Violation> {
    if EXEMPT_PATHS.contains(&relative_path) {
        return Vec::new();
    }
    let code = strip_line_comments(source);
    let mut violations = Vec::new();

    // 1. Direct plain-text `.rs` source copy staged as a Dylint library
    //    (the exact `cli_dylint_parallel_checks.rs` escape from PR #5793).
    for (idx, line) in source.lines().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("//") {
            continue;
        }
        let copies_rust_source = trimmed.contains("cp ") && trimmed.contains(".rs");
        let into_dylint_lib = trimmed.contains("$release")
            || trimmed.contains(".staged")
            || trimmed.contains("@LINT@")
            || trimmed.contains("dylint/libraries")
            || has_cdylib_extension(trimmed);
        if copies_rust_source && into_dylint_lib {
            violations.push(Violation {
                path: format!("{relative_path}:{}", idx + 1),
                reason: "copies plain-text `.rs` source into a fake Dylint library; stage bytes from `synthetic_elf_cdylib` / `synthetic_macho_cdylib` / `synthetic_pe_cdylib` instead".into(),
            });
        }
    }

    // 2. Fake `DYLINT_LIBS` harness writing/staging a library file.
    let builds_fake_dylint_libs_harness = code.contains("DYLINT_LIBS")
        && has_file_write_or_copy(&code)
        && (code.contains("dylint/libraries")
            || has_cdylib_extension(&code)
            || code.contains("blessed_dylint_nightly"));

    // 3. Test writing a toolchain-suffixed (`@nightly` or `@{}` formatted with
    //    `blessed_dylint_nightly()`) Dylint cdylib file.
    let writes_suffixed_dylint_cdylib = has_file_write_or_copy(&code)
        && ((code.contains("@nightly")
            || (code.contains("@{}") && code.contains("blessed_dylint_nightly")))
            && (has_cdylib_extension(&code) || code.contains("lib(\"")));

    // 4. Dylint library validation/marker/uplift/freshness/handoff unit test
    //    writing a `release/lib*.{so,dylib,dll}` cdylib fixture.
    let is_validated_dylint_test_file = relative_path.contains("dylint_library_marker")
        || relative_path.contains("dylint_library_store_handoff")
        || relative_path.contains("dylint_library_store_freshness")
        || relative_path.contains("dylint_library_uplift");
    let writes_validated_release_cdylib = is_validated_dylint_test_file
        && has_file_write_or_copy(&code)
        && (code.contains("release/lib") || has_cdylib_extension(&code));

    if (builds_fake_dylint_libs_harness
        || writes_suffixed_dylint_cdylib
        || writes_validated_release_cdylib)
        && !uses_validated_cdylib_builder_or_real_build(&code)
    {
        violations.push(Violation {
            path: relative_path.to_owned(),
            reason: "constructs a fake Dylint cdylib without `synthetic_elf_cdylib` / `synthetic_macho_cdylib` / `synthetic_pe_cdylib` (or a real cdylib build)".into(),
        });
    }

    violations
}

#[test]
fn workspace_dylint_tests_use_validated_synthetic_cdylibs() {
    let root = common::workspace_root();
    let files = collect_test_sources(&root);
    assert!(
        files.len() > 20,
        "expected test scanner to reach crates/soldr-cli tests; found only {}",
        files.len()
    );

    let mut violations = Vec::new();
    for path in files {
        let relative = path
            .strip_prefix(&root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let Ok(source) = fs::read_to_string(&path) else {
            continue;
        };
        violations.extend(check_source(&relative, &source));
    }

    assert!(
        violations.is_empty(),
        "soldr#5798 (Item #8): fake Dylint cdylib fixtures must use \
         `soldr_core::test_util::{{synthetic_elf_cdylib, synthetic_macho_cdylib, synthetic_pe_cdylib}}` \
         (or a real cdylib compile) so they pass `ValidatedDylintLibrary`:\n{}",
        violations
            .iter()
            .map(|v| format!("  {}: {}", v.path, v.reason))
            .collect::<Vec<_>>()
            .join("\n")
    );
}

#[test]
fn guard_rejects_pre_5797_plain_text_dylint_parallel_check_script() {
    let bad_fixture = r##"
fn install_tools() {
    let lint_lib = format!("libone@{}.so", blessed_dylint_nightly());
    write_script(&cargo_dylint, r#"#!/bin/sh
release="$PWD/target/dylint/libraries/one/release"
mkdir -p "$release"
cp "$PWD/lints/one/src/lib.rs" "$release/.staged.$$"
mv "$release/.staged.$$" "$release/@LINT@"
DYLINT_LIBS="[\"$release/@LINT@\"]" cargo check --workspace
"#);
}
"##;
    let violations = check_source(
        "crates/soldr-cli/tests/cargo_front_door/cli_dylint_parallel_checks.rs",
        bad_fixture,
    );
    assert!(
        violations.len() >= 2,
        "must flag both the plain-text `.rs` copy and missing synthetic builder: {violations:?}"
    );
}

#[test]
fn guard_rejects_plain_text_suffixed_dylint_library_unit_test() {
    let bad_unit = r#"
#[test]
fn fake_handoff() {
    std::fs::write(dir.join("libone@nightly.so"), "first").unwrap();
}
"#;
    let violations = check_source(
        "crates/soldr-cli/src/dylint_library_store_handoff_tests.rs",
        bad_unit,
    );
    assert_eq!(violations.len(), 1, "{violations:?}");
}

#[test]
fn guard_accepts_synthetic_elf_macho_and_pe_cdylib_fixtures() {
    for builder in [
        "soldr_core::test_util::synthetic_elf_cdylib(true, b\"ok\")",
        "soldr_core::test_util::synthetic_macho_cdylib(true, b\"ok\")",
        "soldr_core::test_util::synthetic_pe_cdylib(true, b\"ok\")",
    ] {
        let good = format!(
            "fn fixture() {{\n\
             let bytes = {builder};\n\
             std::fs::write(dir.join(\"libone@nightly-2026-11-13.so\"), bytes).unwrap();\n\
             let _ = \"DYLINT_LIBS\";\n\
             }}"
        );
        let violations = check_source(
            "crates/soldr-cli/tests/cargo_front_door/sample_dylint_test.rs",
            &good,
        );
        assert!(
            violations.is_empty(),
            "valid {builder} fixture must pass: {violations:?}"
        );
    }
}

#[test]
fn guard_ignores_non_dylint_shared_library_fixtures() {
    let rustc_driver = r#"
#[test]
fn fake_rustc_driver() {
    let _ = blessed_dylint_nightly();
    std::fs::write(lib.join("librustc_driver-0123456789abcdef.so"), b"driver").unwrap();
    std::fs::write(fhs.join("libgcc_s.so"), b"").unwrap();
}
"#;
    let violations = check_source(
        "crates/soldr-cli/src/dylint_toolchain_tests.rs",
        rustc_driver,
    );
    assert!(violations.is_empty(), "{violations:?}");
}
