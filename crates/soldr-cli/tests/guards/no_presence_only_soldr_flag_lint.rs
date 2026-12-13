//! soldr#3609: a `SOLDR_*` switch must be read through `crate::core::flag`.
//!
//! `soldr_cli::core::EnvKey::SoldrX.get_os().is_some()` turns the switch ON for `X=0` and
//! `X=false`. The ban is on the *string-literal* spelling only: a named
//! constant (an internal marker, or a path-valued override whose presence is
//! the meaning) is legitimate and is what this lint steers callers toward.
//!
//! Scans every `crates/*/src/**/*.rs`, skipping `*tests.rs` and `tests/` dirs.

use std::fs;
use std::path::{Path, PathBuf};

use crate::common;

const NEEDLE: &str = "var_os(\"SOLDR_";

/// Recursion markers whose presence *is* the meaning, though registered as
/// `Bool` (soldr#4856 moved them from named constants to typed keys).
const PRESENCE_MARKERS: &[(&str, &str)] = &[(
    "SoldrChildShimsActive",
    "shim_dir.rs: set to `1` on the child as a recursion guard; presence-checked by design",
)];

/// The typed spelling of the same bug (soldr#4856): a `Bool` `SOLDR_*` key
/// read with `EnvKey::X.get_os().is_some()` instead of `EnvKey::X.flag()`.
fn typed_presence_only_bool(line: &str) -> Option<&'static str> {
    let (_, after) = line.split_once("EnvKey::Soldr")?;
    let symbol_tail: String = after
        .chars()
        .take_while(char::is_ascii_alphanumeric)
        .collect();
    let rest = after[symbol_tail.len()..].trim_start();
    if !(rest.starts_with(".get_os()") && rest.contains(".is_some()")) {
        return None;
    }
    let symbol = format!("Soldr{symbol_tail}");
    if PRESENCE_MARKERS.iter().any(|(marker, _)| *marker == symbol) {
        return None;
    }
    soldr_cli::core::EnvKey::ALL
        .iter()
        .find(|key| key.symbol() == symbol)
        .filter(|key| key.meta().kind == soldr_cli::core::EnvValueKind::Bool)
        .map(|key| key.name())
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name == "target" || name == "tests" || name.starts_with('.') {
            continue;
        }
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if name.ends_with(".rs") && !name.ends_with("tests.rs") {
            out.push(path);
        }
    }
}

#[test]
fn soldr_switches_are_not_read_by_presence_alone() {
    let crate_root = common::crate_root();
    let root = crate_root
        .parent()
        .expect("soldr-cli crate root lies under workspace crates/");
    let mut files = Vec::new();
    for crate_dir in fs::read_dir(root)
        .expect("read workspace crates directory")
        .flatten()
    {
        collect_rs_files(&crate_dir.path().join("src"), &mut files);
    }
    assert!(!files.is_empty(), "lint found no source files");

    let mut offenders = Vec::new();
    for file in files {
        let Ok(body) = fs::read_to_string(&file) else {
            continue;
        };
        let relative = file
            .strip_prefix(root)
            .expect("source file lies under the workspace crates directory")
            .to_string_lossy()
            .replace('\\', "/");
        for (index, line) in body.lines().enumerate() {
            if line.trim_start().starts_with("//") {
                continue;
            }
            if line.contains(NEEDLE) && line.contains(".is_some()") {
                offenders.push(format!("{relative}:{}: {}", index + 1, line.trim()));
            }
            if let Some(name) = typed_presence_only_bool(line) {
                offenders.push(format!(
                    "{relative}:{}: {name}: {} (use `.flag()`)",
                    index + 1,
                    line.trim()
                ));
            }
        }
    }

    assert!(
        offenders.is_empty(),
        "presence-only read of a SOLDR_* switch (`=0` would turn it ON). Use \
         `crate::core::flag` (soldr#3609), or a named marker/path constant:\n  {}",
        offenders.join("\n  ")
    );
}
