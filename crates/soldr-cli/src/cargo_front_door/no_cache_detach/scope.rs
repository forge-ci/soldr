//! Which outputs under one `<target>` a no-cache build may replace (soldr#5950).
//!
//! Several independent Cargo builds share a target root. `cargo dylint` builds
//! only below `dylint/target` and `dylint/libraries`, and `soldr lint` gives
//! each cross-target check its own target directory below `lint-targets`.
//! Cargo locks each of those trees separately. A preflight that looked at the
//! whole root therefore refused because of builds it cannot collide with:
//! `soldr lint` starts Clippy and Dylint together, and each blocked the other.

use std::ffi::OsStr;
use std::path::Path;

use crate::lint_steps_parallel::LINT_TARGETS_DIR;

/// The part of a target root that one build writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DetachScope {
    /// `cargo dylint`: `dylint/target` and `dylint/libraries`.
    Dylint,
    /// Every other build: all of the root except the nested target trees.
    Cargo,
}

/// The build that owns a path below a target root.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Owner {
    Dylint,
    LintTarget,
    Cargo,
}

impl Owner {
    fn of(relative: &Path) -> Self {
        let mut components = relative.components().map(|part| part.as_os_str());
        let first = components.next();
        if first == Some(OsStr::new(LINT_TARGETS_DIR)) {
            return Self::LintTarget;
        }
        // A custom Cargo profile may be called `dylint`, so the first
        // component alone does not prove that cargo-dylint owns the tree.
        let nested = components
            .next()
            .is_some_and(|name| name == "target" || name == "libraries");
        if first == Some(OsStr::new("dylint")) && nested {
            Self::Dylint
        } else {
            Self::Cargo
        }
    }
}

impl DetachScope {
    pub(super) fn for_args(args: &[String]) -> Self {
        if super::super::first_cargo_subcommand(args) == Some("dylint") {
            Self::Dylint
        } else {
            Self::Cargo
        }
    }

    /// Whether this build may replace, or must lock, the file `relative`.
    pub(super) fn owns(self, relative: &Path) -> bool {
        match self {
            Self::Dylint => Owner::of(relative) == Owner::Dylint,
            Self::Cargo => Owner::of(relative) == Owner::Cargo,
        }
    }

    /// Whether the directory `relative` can hold files this build owns.
    pub(super) fn enters(self, relative: &Path) -> bool {
        self.owns(relative) || (self == Self::Dylint && relative == Path::new("dylint"))
    }
}
