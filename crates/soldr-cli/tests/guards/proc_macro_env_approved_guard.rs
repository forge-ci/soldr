//! Keeps the names `ban_proc_macro_env_read` approves in step with zccache's
//! cache key (forge-ci/zccache#1806).
//!
//! A proc macro's environment reads are invisible to rustc, so an approved
//! name is safe only if zccache keys it anyway. Pairs with
//! `dylints/soldr_dylints/src/proc_macro_env_approved.txt`.
//!
//! TODO(forge-ci/zccache#1806): an approved name must also be visible to
//! compiles. zccache's list of variables left visible to a compile is still
//! being built in `zccache-core/src/key_env.rs`. Once it lands, assert in
//! `every_approved_name_is_in_the_cache_key` that each name is on it too.

use crate::common;
use std::fs;
use zccache::core::key_env::is_conservatively_keyed_cargo_env;

const APPROVED_REL: &str = "dylints/soldr_dylints/src/proc_macro_env_approved.txt";

/// Names checked for each approved prefix: what Cargo sets today, and one it
/// does not, so that the prefix as a whole must be keyed.
const PREFIX_SAMPLES: &[(&str, &[&str])] = &[(
    "CARGO_PKG_",
    &[
        "AUTHORS",
        "DESCRIPTION",
        "HOMEPAGE",
        "LICENSE",
        "LICENSE_FILE",
        "NAME",
        "README",
        "REPOSITORY",
        "RUST_VERSION",
        "VERSION",
        "VERSION_MAJOR",
        "VERSION_MINOR",
        "VERSION_PATCH",
        "VERSION_PRE",
        "ADDED_LATER",
    ],
)];

fn approved_entries() -> Vec<String> {
    let path = common::workspace_root().join(APPROVED_REL);
    let raw =
        fs::read_to_string(&path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
    raw.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_owned)
        .collect()
}

#[test]
fn every_approved_name_is_in_the_cache_key() {
    let entries = approved_entries();
    assert!(!entries.is_empty(), "{APPROVED_REL} approves nothing");
    for entry in entries {
        let names = match entry.strip_suffix('*') {
            None => vec![entry],
            Some(prefix) => {
                let (_, samples) = PREFIX_SAMPLES
                    .iter()
                    .find(|(known, _)| *known == prefix)
                    .unwrap_or_else(|| panic!("add names to PREFIX_SAMPLES for `{prefix}*`"));
                samples.iter().map(|end| format!("{prefix}{end}")).collect()
            }
        };
        for name in names {
            assert!(
                is_conservatively_keyed_cargo_env(&name),
                "{APPROVED_REL} approves `{name}`, but zccache does not key it when a proc \
                 macro may read it untracked, so a cached result could be wrong; remove it"
            );
        }
    }
}

/// `CARGO_MANIFEST_DIR` is the tempting one: compiles see it, the key does not.
#[test]
fn manifest_dir_stays_unapproved() {
    assert!(!is_conservatively_keyed_cargo_env("CARGO_MANIFEST_DIR"));
    assert!(approved_entries()
        .iter()
        .all(|entry| !"CARGO_MANIFEST_DIR".starts_with(entry.trim_end_matches('*'))));
}
