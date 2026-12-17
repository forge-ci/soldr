//! Sweep orphan `.rmeta` files left behind by a failed cargo build.
//!
//! A non-zero cargo exit can leave an `.rmeta` with no companion `.rlib`
//! (rmeta emitted, then rustc aborted before the codegen pass) in
//! `target/[<triple>/]<profile>/deps/`. Subsequent invocations then fail with
//! `E0463: can't find crate`, because cargo passes `--extern X=orphan.rmeta`
//! to dependents and rustc cannot link an rmeta-only crate. See soldr#410.
//!
//! soldr#2996: this lived in the deleted `rust_plan` module and took a target
//! cache plan, so it only ever ran for callers who had opted into the target
//! cache -- i.e. never on a default build, which is precisely when a failed
//! build leaves orphans behind. It now takes the target directory the front
//! door already resolves, so the sweep works for everyone.

/// True when a failed or aborted Cargo invocation can leave codegen-aborted
/// orphan `.rmeta` files behind (soldr#410). Metadata-only subcommands
/// (`check`, `c`, `clippy`, `dylint`) emit `--emit=dep-info,metadata` without
/// `.rlib` companions, so sweeping their target tree after a failure risks
/// deleting valid cached check outputs and forcing warm-rerun cache misses
/// (soldr#4131).
pub(crate) fn should_prune_orphan_rmetas(args: &[String]) -> bool {
    !matches!(
        super::subcommand::first_cargo_subcommand(args),
        Some("check" | "c" | "clippy" | "dylint")
    )
}

pub(crate) fn prune_orphan_rmetas_after_failed_build(target_root: &std::path::Path) -> usize {
    let mut total = 0usize;
    for deps_dir in find_deps_dirs(target_root, 3) {
        total = total.saturating_add(prune_orphan_rmetas_in_deps(&deps_dir));
    }
    if total > 0 {
        eprintln!(
            "soldr: pruned {total} orphan .rmeta file(s) under {} after failed cargo build (soldr#410)",
            target_root.display()
        );
    }
    total
}

/// Locate `deps/` subdirectories under `root` up to `max_depth` levels
/// deep (inclusive). Designed to find the cargo `target/[<triple>/]<profile>/deps/`
/// trees without descending into unrelated directories like `incremental/`,
/// `build/`, or `doc/`.
fn find_deps_dirs(root: &std::path::Path, max_depth: usize) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    walk_for_deps_dirs(root, max_depth, &mut out);
    out
}

fn walk_for_deps_dirs(
    dir: &std::path::Path,
    remaining_depth: usize,
    out: &mut Vec<std::path::PathBuf>,
) {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        if !ft.is_dir() {
            continue;
        }
        let path = entry.path();
        if path.file_name().is_some_and(|n| n == "deps") {
            out.push(path.clone());
            // Do not descend further: cargo never nests another `deps/`
            // inside a `deps/`, and we want to keep the walk shallow.
            continue;
        }
        if remaining_depth > 0 {
            walk_for_deps_dirs(&path, remaining_depth - 1, out);
        }
    }
}

// ---------------------------------------------------------------------------
// Pre-populated target/ restore guard (issue #480).
// ---------------------------------------------------------------------------
//
// When `cargo chef cook` (or any prior `soldr cargo build`) has populated
// `target/`, running `zccache rust-plan restore` on top of the existing tree
// can produce the failure mode described in #480: `restored_file_count: 0 /
// artifact_absent_from_restored_plan: 1`, followed by cargo failing because
// the expected `.rmeta` files aren't where it left them.
//
// This guard detects that case (cargo `.fingerprint/` dirs already on disk)
// and skips restore, letting cargo work with the existing target tree. The
// warm-restore short-circuit (#229) covers the in-job repeat case where the
// plan inputs hash matches; this guard covers the cross-context case where
// cook saved one plan and the consumer build computes a different inputs
// hash but reuses the same target/.

/// Env var to override the prepopulated-target restore guard. When set to a
/// truthy value (anything other than "", "0", "false", "no", "off") the
/// guard is bypassed and `rust-plan restore` runs even when the target tree
/// already contains cargo fingerprints. Provided as an escape hatch for users
/// who specifically want the old behavior.
pub(crate) const SOLDR_FORCE_RESTORE_ENV_VAR: &str = "SOLDR_RUST_PLAN_FORCE_RESTORE";

/// Hold the profile directory's cargo build lock (`<profile>/.cargo-lock`,
/// the parent of `deps/`) for the length of a prune, or `None` when another
/// cargo holds it (soldr#3442). A concurrent build's `.rmeta` has no `.rlib`
/// yet, so it looks exactly like an orphan; the lock is the only signal that
/// separates the two. A missing lock file means no cargo ever built here, so
/// there is nothing to protect.
fn lock_profile_dir_for_prune(deps_dir: &std::path::Path) -> Option<Option<std::fs::File>> {
    let lock_path = deps_dir.parent()?.join(".cargo-lock");
    let Ok(file) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
    else {
        return Some(None);
    };
    match file.try_lock() {
        Ok(()) => Some(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => None,
        // An unsupported or failing lock cannot vouch that no build is
        // running, so keep every file.
        Err(std::fs::TryLockError::Error(_)) => None,
    }
}

/// Delete `.rmeta` files in `deps_dir` that have no companion library, unless
/// another cargo build currently holds the profile's build lock.
fn prune_orphan_rmetas_in_deps(deps_dir: &std::path::Path) -> usize {
    let Some(_build_lock) = lock_profile_dir_for_prune(deps_dir) else {
        eprintln!(
            "soldr: skipping orphan .rmeta prune under {}: another cargo build holds its lock (soldr#3442)",
            deps_dir.display()
        );
        return 0;
    };
    let entries = match std::fs::read_dir(deps_dir) {
        Ok(e) => e,
        Err(_) => return 0,
    };

    let mut rmeta_paths: Vec<std::path::PathBuf> = Vec::new();
    let mut companion_stems: std::collections::HashSet<std::ffi::OsString> =
        std::collections::HashSet::new();

    for entry in entries.flatten() {
        let file_type = match entry.file_type() {
            Ok(ft) => ft,
            Err(_) => continue,
        };
        if !file_type.is_file() {
            continue;
        }
        let path = entry.path();
        let Some(ext) = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
        else {
            continue;
        };
        let Some(stem) = path.file_stem() else {
            continue;
        };
        match ext.as_str() {
            "rmeta" => rmeta_paths.push(path.clone()),
            "rlib" | "so" | "dylib" => {
                companion_stems.insert(stem.to_owned());
            }
            // Windows `cdylib` / `proc-macro` outputs omit the `lib` prefix
            // (`foo-<hash>.dll`) while their metadata keeps it (`libfoo-<hash>.rmeta`).
            "dll" => {
                companion_stems.insert(stem.to_owned());
                if let Some(stem_str) = stem.to_str() {
                    if !stem_str.starts_with("lib") {
                        companion_stems.insert(std::ffi::OsString::from(format!("lib{stem_str}")));
                    }
                }
            }
            _ => {}
        }
    }

    let mut deleted = 0;
    for rmeta in rmeta_paths {
        let Some(stem) = rmeta.file_stem() else {
            continue;
        };
        if companion_stems.contains(stem) || is_metadata_only_unit(&rmeta) {
            continue;
        }
        match std::fs::remove_file(&rmeta) {
            Ok(()) => deleted += 1,
            Err(e) => eprintln!(
                "soldr warning: failed to prune orphan rmeta {}: {e}",
                rmeta.display()
            ),
        }
    }
    deleted
}

/// True when rustc's dep-info for the unit owning `rmeta` declares the
/// `.rmeta` as its only library output: a `cargo check`/`clippy`/Dylint unit
/// (`--emit=dep-info,metadata`) that completed and never owes an `.rlib`.
/// Such an rmeta is a valid, cached result, not a soldr#410 orphan; pruning
/// it after a failed lint forced the next run to recheck every dependency
/// (soldr#3968). Missing or unreadable dep-info keeps the soldr#410 prune.
fn is_metadata_only_unit(rmeta: &std::path::Path) -> bool {
    let (Some(dir), Some(name)) = (rmeta.parent(), rmeta.file_stem().and_then(|s| s.to_str()))
    else {
        return false;
    };
    let unit = name.strip_prefix("lib").unwrap_or(name);
    let dep_info = std::fs::read_to_string(dir.join(format!("{unit}.d"))).or_else(|_| {
        if unit != name {
            std::fs::read_to_string(dir.join(format!("{name}.d")))
        } else {
            Err(std::io::Error::from(std::io::ErrorKind::NotFound))
        }
    });
    let Ok(dep_info) = dep_info else {
        return false;
    };
    let mut lists_rmeta = false;
    for target in dep_info_targets(&dep_info) {
        let file_name = target.rsplit(['/', '\\']).next().unwrap_or(target);
        let (target_stem, target_ext) = match file_name.rsplit_once('.') {
            Some((s, e)) => (s, Some(e)),
            None => (file_name, None),
        };
        if target_stem != name {
            continue;
        }
        match target_ext {
            Some("rmeta") => lists_rmeta = true,
            Some(_) => return false,
            None => {}
        }
    }
    lists_rmeta
}

/// Output paths of a Makefile-style dep-info file: each unindented,
/// non-comment rule line's text before the `: ` separator.
fn dep_info_targets(dep_info: &str) -> impl Iterator<Item = &str> {
    dep_info.lines().filter_map(|line| {
        if line.starts_with('#') || line.starts_with(char::is_whitespace) {
            return None;
        }
        line.split_once(": ")
            .map(|(target, _)| target)
            .or_else(|| line.strip_suffix(':'))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile_with_rmeta() -> (
        kernal_api::fs::TemporaryDirectory,
        std::path::PathBuf,
        std::path::PathBuf,
    ) {
        let root = kernal_api::fs::TemporaryDirectory::new().expect("temp root");
        let profile = root.path().join("debug");
        let deps = profile.join("deps");
        std::fs::create_dir_all(&deps).expect("deps");
        let rmeta = deps.join("libinflight.rmeta");
        std::fs::write(&rmeta, b"in flight").expect("rmeta");
        (root, profile, rmeta)
    }

    #[test]
    fn prune_leaves_rmeta_alone_while_another_build_holds_the_lock() {
        let (root, profile, rmeta) = profile_with_rmeta();
        let other_build = std::fs::File::create(profile.join(".cargo-lock")).expect("lock file");
        other_build.lock().expect("other build takes the lock");

        assert_eq!(prune_orphan_rmetas_after_failed_build(root.path()), 0);
        assert!(rmeta.exists(), "a concurrent build's .rmeta must survive");

        drop(other_build);
        assert_eq!(prune_orphan_rmetas_after_failed_build(root.path()), 1);
        assert!(!rmeta.exists());
    }

    #[test]
    fn prune_proceeds_when_no_cargo_ever_created_the_lock() {
        let (root, _profile, rmeta) = profile_with_rmeta();
        assert_eq!(prune_orphan_rmetas_after_failed_build(root.path()), 1);
        assert!(!rmeta.exists());
    }

    /// soldr#3968: `cargo check`/`clippy`/Dylint emit metadata-only units, so
    /// their `.rmeta` never has an `.rlib`. Rustc's dep-info names the outputs
    /// the unit was asked for; one that lists only `.rmeta` is a complete
    /// check result, not an orphan, and must survive a failed lint.
    #[test]
    fn prune_keeps_metadata_only_check_outputs_after_a_failed_lint() {
        let root = kernal_api::fs::TemporaryDirectory::new().expect("temp root");
        let deps = root.path().join("x86_64-unknown-linux-gnu/debug/deps");
        std::fs::create_dir_all(&deps).expect("deps");
        let check = deps.join("libsoup-1111.rmeta");
        std::fs::write(&check, b"meta").expect("rmeta");
        std::fs::write(
            deps.join("soup-1111.d"),
            format!(
                "{0}/soup-1111.d: src/lib.rs\n\n{0}/libsoup-1111.rmeta: src/lib.rs\n\nsrc/lib.rs:\n",
                deps.display()
            ),
        )
        .expect("dep-info");
        // soldr#410: a codegen unit that aborted after emitting metadata.
        let orphan = deps.join("libpango-2222.rmeta");
        std::fs::write(&orphan, b"meta").expect("rmeta");
        std::fs::write(
            deps.join("pango-2222.d"),
            format!(
                "{0}/libpango-2222.rlib: src/lib.rs\n\n{0}/libpango-2222.rmeta: src/lib.rs\n\nsrc/lib.rs:\n",
                deps.display()
            ),
        )
        .expect("dep-info");

        assert_eq!(prune_orphan_rmetas_after_failed_build(root.path()), 1);
        assert!(
            check.exists(),
            "a check-mode .rmeta is a valid cached output"
        );
        assert!(
            !orphan.exists(),
            "a codegen unit missing its .rlib is still pruned"
        );
    }

    /// soldr#4131: Windows cross-target `cdylib`/`proc-macro` outputs drop the
    /// `lib` prefix (`foo-1111.dll`) while metadata keeps it (`libfoo-1111.rmeta`),
    /// and Windows dep-info lines use `\` separators that Unix `Path::file_stem`
    /// fails to split. Neither is a soldr#410 orphan and both must survive.
    #[test]
    fn prune_keeps_windows_dll_companion_and_backslash_dep_info_rmetas() {
        let root = kernal_api::fs::TemporaryDirectory::new().expect("temp root");
        let deps = root.path().join("x86_64-pc-windows-msvc/debug/deps");
        std::fs::create_dir_all(&deps).expect("deps");

        let dll = deps.join("bosn_macros-1111.dll");
        let dll_rmeta = deps.join("libbosn_macros-1111.rmeta");
        std::fs::write(&dll, b"dll").expect("dll");
        std::fs::write(&dll_rmeta, b"meta").expect("dll rmeta");
        std::fs::write(
            deps.join("bosn_macros-1111.d"),
            "C:\\repo\\target\\x86_64-pc-windows-msvc\\debug\\deps\\bosn_macros-1111.dll: src\\lib.rs\n\
             C:\\repo\\target\\x86_64-pc-windows-msvc\\debug\\deps\\libbosn_macros-1111.rmeta: src\\lib.rs\n",
        )
        .expect("dll dep-info");

        let check_rmeta = deps.join("libbosn_core-2222.rmeta");
        std::fs::write(&check_rmeta, b"meta").expect("check rmeta");
        std::fs::write(
            deps.join("bosn_core-2222.d"),
            "C:\\repo\\target\\x86_64-pc-windows-msvc\\debug\\deps\\bosn_core-2222.d: src\\lib.rs\n\n\
             C:\\repo\\target\\x86_64-pc-windows-msvc\\debug\\deps\\libbosn_core-2222.rmeta: src\\lib.rs\n",
        )
        .expect("check dep-info");

        assert_eq!(prune_orphan_rmetas_after_failed_build(root.path()), 0);
        assert!(
            dll_rmeta.exists(),
            "Windows .dll companion (without lib prefix) must protect lib*.rmeta"
        );
        assert!(
            check_rmeta.exists(),
            "metadata-only .rmeta with Windows backslash dep-info paths must survive"
        );
    }

    #[test]
    fn should_prune_orphan_rmetas_skips_metadata_only_subcommands() {
        for cmd in [
            vec!["check".to_string()],
            vec!["c".to_string()],
            vec![
                "clippy".to_string(),
                "--target".into(),
                "x86_64-pc-windows-msvc".into(),
            ],
            vec!["dylint".to_string(), "--all".into()],
        ] {
            assert!(
                !should_prune_orphan_rmetas(&cmd),
                "metadata-only subcommand {cmd:?} must not trigger orphan rmeta pruning"
            );
        }
        for cmd in [
            vec!["build".to_string()],
            vec!["test".to_string()],
            vec!["nextest".to_string(), "run".into()],
            vec!["rustc".to_string()],
        ] {
            assert!(
                should_prune_orphan_rmetas(&cmd),
                "codegen subcommand {cmd:?} must keep orphan rmeta pruning"
            );
        }
    }
}
