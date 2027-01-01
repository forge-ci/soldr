//! Compile inputs named by the sources themselves.
//!
//! A package's compile can read files outside its own directory:
//! `include_str!` / `include_bytes!` / `include!` targets and the
//! `rerun-if-changed` paths a build script declares. Those files must be in
//! the key, or an edit to one replays a verdict that no longer holds.
//!
//! This reads the literal spellings only. It can only add inputs: a path
//! assembled at run time, or one a proc macro opens, is still not seen.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use super::key::Snapshot;

const INCLUDE_MACROS: &[&str] = &["include_str!", "include_bytes!", "include!"];
const RERUN: &str = "rerun-if-changed=";

/// Which base a literal path resolves against.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Base {
    /// The directory of the file naming it (`include_str!("x")`).
    File,
    /// The package root (`CARGO_MANIFEST_DIR`, and build-script paths).
    Package,
}

/// Repo-relative files and directories the sources name.
#[derive(Debug, Default)]
pub(super) struct External {
    files: BTreeSet<String>,
    dirs: BTreeSet<String>,
}

impl External {
    pub(super) fn contains(&self, path: &str) -> bool {
        self.files.contains(path) || self.dirs.iter().any(|dir| under(path, dir))
    }

    /// Scan `sources` (repo-relative `.rs` paths). `Err` names an input that
    /// exists but that git cannot fingerprint, so nothing may be skipped.
    pub(super) fn scan<'a>(
        snapshot: &Snapshot,
        package_roots: &[String],
        sources: impl Iterator<Item = &'a String>,
    ) -> Result<Self, String> {
        let mut found = Self::default();
        for source in sources {
            let Ok(bytes) = std::fs::read(snapshot.root.join(source)) else {
                continue; // deleted: its absence already changes the digest
            };
            let text = String::from_utf8_lossy(&bytes);
            let file_dir = source.rsplit_once('/').map_or("", |(dir, _)| dir);
            let package = package_roots
                .iter()
                .filter(|root| under(source, root))
                .max_by_key(|root| root.len())
                .map_or("", String::as_str);
            for (base, literal) in references(&text) {
                let dir = match base {
                    Base::File => file_dir,
                    Base::Package => package,
                };
                found.add(snapshot, dir, &literal, source)?;
            }
        }
        Ok(found)
    }

    fn add(
        &mut self,
        snapshot: &Snapshot,
        dir: &str,
        literal: &str,
        source: &str,
    ) -> Result<(), String> {
        let invisible =
            || format!("`{source}` reads `{literal}`, which git does not track in this checkout");
        let Some(path) = resolve(dir, literal) else {
            // Above the repo root.
            return if snapshot.root.join(dir).join(literal).exists() {
                Err(invisible())
            } else {
                Ok(())
            };
        };
        if snapshot.tracked.contains_key(&path) || snapshot.dirty.contains_key(&path) {
            self.files.insert(path);
        } else if snapshot
            .tracked
            .keys()
            .chain(snapshot.dirty.keys())
            .any(|entry| under(entry, &path))
        {
            self.dirs.insert(path);
        } else if snapshot.root.join(&path).is_file() {
            return Err(invisible());
        }
        Ok(())
    }
}

fn under(path: &str, dir: &str) -> bool {
    dir.is_empty()
        || path
            .strip_prefix(dir)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Join `literal` onto the repo-relative `dir`, lexically. `None` when the
/// result leaves the repo.
fn resolve(dir: &str, literal: &str) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    let joined: PathBuf = Path::new(dir).join(literal);
    for component in joined.components() {
        match component {
            Component::Normal(part) => parts.push(part.to_str()?.to_string()),
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(parts.join("/"))
}

/// Every literal path `text` names.
fn references(text: &str) -> Vec<(Base, String)> {
    let mut found = Vec::new();
    for name in INCLUDE_MACROS {
        for (at, _) in text.match_indices(name) {
            let Some(args) = text[at + name.len()..].trim_start().strip_prefix('(') else {
                continue;
            };
            let (code, literals) = arguments(args);
            if code.contains("env!") {
                // `OUT_DIR` output is decided by the build script's inputs.
                if literals.first().map(String::as_str) == Some("CARGO_MANIFEST_DIR") {
                    let rest = literals[1..].concat();
                    found.push((Base::Package, rest.trim_start_matches('/').to_string()));
                }
            } else if !literals.is_empty() {
                found.push((Base::File, literals.concat()));
            }
        }
    }
    for (at, _) in text.match_indices(RERUN) {
        let rest = &text[at + RERUN.len()..];
        let literal = rest.split(['"', '\n']).next().unwrap_or("");
        if !literal.is_empty() && !literal.contains('{') {
            found.push((Base::Package, literal.to_string()));
        }
    }
    found.retain(|(_, literal)| !literal.is_empty());
    found
}

/// Split a macro's argument text, up to its closing parenthesis, into the
/// code outside string literals and the literals in order.
fn arguments(text: &str) -> (String, Vec<String>) {
    let (mut code, mut literals) = (String::new(), Vec::new());
    let mut depth = 0usize;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                let mut literal = String::new();
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' => literal.extend(chars.next()),
                        other => literal.push(other),
                    }
                }
                literals.push(literal);
                continue;
            }
            '(' => depth += 1,
            ')' if depth == 0 => break,
            ')' => depth -= 1,
            _ => {}
        }
        code.push(c);
    }
    (code, literals)
}
