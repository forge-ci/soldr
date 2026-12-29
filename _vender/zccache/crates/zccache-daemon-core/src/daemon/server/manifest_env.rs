//! Output-byte portability proof for `CARGO_MANIFEST_DIR` and `CARGO_MANIFEST_PATH`.
//!
//! Extends [`super::out_dir`]'s post-compile `outputs_omit_text` proof to
//! `CARGO_MANIFEST_DIR` and `CARGO_MANIFEST_PATH` (forge-ci/soldr#4536):
//!
//! * When a crate uses `include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/data.txt"))`
//!   or reads `CARGO_MANIFEST_PATH` without embedding the physical path string in
//!   its compiler outputs (`.rlib`, `.rmeta`, etc.), the artifact is proven
//!   path-independent and records a root-relative identity token so it hits
//!   across sibling worktrees and CI slots via the Shared Portable Key.
//! * When any compiler output contains the physical path (for example,
//!   `pub const DIR: &str = env!("CARGO_MANIFEST_DIR");`), the physical path is
//!   retained so the artifact stays strictly quarantined to the checkout's
//!   Exclusive Full-Repo-Path Namespace.

use super::*;

const ROOT_RELATIVE_MANIFEST_DIR_PREFIX: &str = "zccache:root-relative-manifest-dir:v1:";
const ROOT_RELATIVE_MANIFEST_PATH_PREFIX: &str = "zccache:root-relative-manifest-path:v1:";
const ROOT_RELATIVE_CLIPPY_CONF_DIR_PREFIX: &str = "zccache:root-relative-clippy-conf-dir:v1:";

/// Root-relative env-dep identity tokens previously recorded on a depgraph
/// context that match the requesting compile's current environment.
#[derive(Debug, Default)]
pub(super) struct RecordedRootRelativeEnvDeps {
    pub(super) out_dir: Option<String>,
    pub(super) manifest_dir: Option<String>,
    pub(super) manifest_path: Option<String>,
    pub(super) clippy_conf_dir: Option<String>,
}

/// Certified physical paths to replay in rustc dep-info after a cross-worktree
/// hit whose env-dep identities were proven location-independent.
#[derive(Debug, Default)]
pub(super) struct CertifiedRustcDepInfo {
    pub(super) out_dir: Option<CertifiedOutDir>,
    pub(super) manifest_dir: Option<String>,
    pub(super) manifest_path: Option<String>,
}

impl CertifiedRustcDepInfo {
    pub(super) fn is_empty(&self) -> bool {
        self.out_dir.is_none() && self.manifest_dir.is_none() && self.manifest_path.is_none()
    }
}

/// Strip `root` from `path`, falling back to canonicalized comparison when
/// `root` or `path` crosses a symlinked worktree boundary (`A4-11`).
fn strip_key_root_canonical_aware(path: &Path, root: &Path) -> Option<std::path::PathBuf> {
    if let Ok(rel) = path.strip_prefix(root) {
        return Some(rel.to_path_buf());
    }
    if !path.is_absolute() || !root.is_absolute() {
        return None;
    }
    let canon_root = std::fs::canonicalize(root).ok()?;
    if let Ok(rel) = path.strip_prefix(&canon_root) {
        return Some(rel.to_path_buf());
    }
    let canon_path = std::fs::canonicalize(path).ok()?;
    canon_path
        .strip_prefix(&canon_root)
        .ok()
        .map(Path::to_path_buf)
}

/// Root-relative token for `CARGO_MANIFEST_DIR` when path remapping is active
/// and the manifest directory lies at or beneath `key_root`.
pub(super) fn root_relative_manifest_dir_value(
    client_env: Option<&[(String, String)]>,
    key_root: Option<&Path>,
) -> Option<String> {
    if !path_remap_auto_enabled(client_env) {
        return None;
    }
    let root = key_root?;
    let manifest_dir = Path::new(rustc_env_dep_value(client_env, "CARGO_MANIFEST_DIR")?);
    if !manifest_dir.is_absolute() {
        return None;
    }
    let normalized_manifest = NormalizedPath::new(manifest_dir);
    let relative = strip_key_root_canonical_aware(normalized_manifest.as_path(), root)?;
    let relative = crate::core::path::normalize_for_key(&relative);
    let suffix = if relative.is_empty() {
        "."
    } else {
        relative.as_str()
    };
    Some(format!("{ROOT_RELATIVE_MANIFEST_DIR_PREFIX}{suffix}"))
}

/// Root-relative token for `CARGO_MANIFEST_PATH` when path remapping is active
/// and the manifest file lies beneath `key_root`.
pub(super) fn root_relative_manifest_path_value(
    client_env: Option<&[(String, String)]>,
    key_root: Option<&Path>,
) -> Option<String> {
    if !path_remap_auto_enabled(client_env) {
        return None;
    }
    let root = key_root?;
    let manifest_path = Path::new(rustc_env_dep_value(client_env, "CARGO_MANIFEST_PATH")?);
    if !manifest_path.is_absolute() {
        return None;
    }
    let normalized_manifest = NormalizedPath::new(manifest_path);
    let relative = strip_key_root_canonical_aware(normalized_manifest.as_path(), root)?;
    let relative = crate::core::path::normalize_for_key(&relative);
    (!relative.is_empty()).then(|| format!("{ROOT_RELATIVE_MANIFEST_PATH_PREFIX}{relative}"))
}

/// Content hash of `clippy.toml` and `.clippy.toml` inside `conf_dir`.
/// Missing files hash as distinct `"absent"` markers; unreadable files fail
/// closed (`None`).
fn clippy_conf_dir_content_hash(conf_dir: &Path) -> Option<String> {
    let mut hasher = crate::hash::StreamHasher::new();
    hasher.update(b"zccache-clippy-conf-dir-v1\0");
    for name in ["clippy.toml", ".clippy.toml"] {
        hasher.update(name.as_bytes());
        hasher.update(b"\0");
        match std::fs::read(conf_dir.join(name)) {
            Ok(bytes) => {
                hasher.update(b"present\0");
                hasher.update(&(bytes.len() as u64).to_le_bytes());
                hasher.update(&bytes);
                hasher.update(b"\0");
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                hasher.update(b"absent\0");
            }
            Err(_) => return None,
        }
    }
    Some(hasher.finalize().to_hex())
}

/// Root-relative token for `CLIPPY_CONF_DIR` when path remapping is active and
/// the config directory lies at or beneath `key_root` (`T1-7`). Folds the
/// contents of `clippy.toml` and `.clippy.toml` so config edits always re-key.
pub(super) fn root_relative_clippy_conf_dir_value(
    client_env: Option<&[(String, String)]>,
    key_root: Option<&Path>,
) -> Option<String> {
    if !path_remap_auto_enabled(client_env) {
        return None;
    }
    let root = key_root?;
    let conf_dir = Path::new(rustc_env_dep_value(client_env, "CLIPPY_CONF_DIR")?);
    if !conf_dir.is_absolute() {
        return None;
    }
    let normalized_conf = NormalizedPath::new(conf_dir);
    let relative = strip_key_root_canonical_aware(normalized_conf.as_path(), root)?;
    let relative = crate::core::path::normalize_for_key(&relative);
    let suffix = if relative.is_empty() {
        "."
    } else {
        relative.as_str()
    };
    let conf_hash = clippy_conf_dir_content_hash(conf_dir)?;
    Some(format!(
        "{ROOT_RELATIVE_CLIPPY_CONF_DIR_PREFIX}{suffix}:conf={conf_hash}"
    ))
}

/// Prove from compiler output bytes whether `CARGO_MANIFEST_DIR`,
/// `CARGO_MANIFEST_PATH`, or `CLIPPY_CONF_DIR` was used solely as a
/// compile-time lookup path and can be stored under its root-relative portable
/// token.
pub(super) fn portable_manifest_env_store_value(
    client_env: Option<&[(String, String)]>,
    name: &str,
    key_root: Option<&Path>,
    outputs: &[RustcOutputFile],
) -> Option<String> {
    let candidate = match name {
        "CARGO_MANIFEST_DIR" => root_relative_manifest_dir_value(client_env, key_root)?,
        "CARGO_MANIFEST_PATH" => root_relative_manifest_path_value(client_env, key_root)?,
        "CLIPPY_CONF_DIR" => root_relative_clippy_conf_dir_value(client_env, key_root)?,
        _ => return None,
    };
    let physical = rustc_env_dep_value(client_env, name)?;
    outputs_omit_text(outputs, physical).then_some(candidate)
}

/// Resolve all root-relative env-dep tokens (`OUT_DIR`, `CARGO_MANIFEST_DIR`,
/// `CARGO_MANIFEST_PATH`, `CLIPPY_CONF_DIR`) that this context's entry
/// previously proved portable.
///
/// Reads the depgraph, so callers must invoke this *before* acquiring any
/// depgraph context guard.
pub(super) fn recorded_root_relative_env_deps(
    state: &SharedState,
    context_key: &ContextKey,
    client_env: Option<&[(String, String)]>,
) -> RecordedRootRelativeEnvDeps {
    recorded_root_relative_env_deps_for_root(state, context_key, client_env, None)
}

/// Like [`recorded_root_relative_env_deps`], preferring the active request's
/// own `request_key_root` over a frozen shared `ContextEntry.key_root` (`A4-11`)
/// so `T1-3` shared external crates rebase `CLIPPY_CONF_DIR`/`CARGO_MANIFEST_DIR`/
/// `OUT_DIR` cleanly across sibling worktrees.
pub(super) fn recorded_root_relative_env_deps_for_root(
    state: &SharedState,
    context_key: &ContextKey,
    client_env: Option<&[(String, String)]>,
    request_key_root: Option<&Path>,
) -> RecordedRootRelativeEnvDeps {
    let graph = state.dep_graph.load();
    let Some(env_deps) = graph.get_rustc_env_deps(context_key) else {
        return RecordedRootRelativeEnvDeps::default();
    };
    let stored_root = if request_key_root.is_none() {
        graph.get_key_root(context_key)
    } else {
        None
    };
    let key_root_path =
        request_key_root.or_else(|| stored_root.as_ref().map(NormalizedPath::as_path));

    let matches_recorded = |dep_name: &str, candidate: Option<String>| -> Option<String> {
        let candidate = candidate?;
        let recorded = env_deps
            .iter()
            .find_map(|(dep, hash)| (dep == dep_name).then_some(*hash))??;
        (crate::depgraph::hash_env_dep_value(Some(&candidate)) == Some(recorded))
            .then_some(candidate)
    };

    RecordedRootRelativeEnvDeps {
        out_dir: matches_recorded(
            "OUT_DIR",
            root_relative_out_dir_value(client_env, key_root_path),
        ),
        manifest_dir: matches_recorded(
            "CARGO_MANIFEST_DIR",
            root_relative_manifest_dir_value(client_env, key_root_path),
        ),
        manifest_path: matches_recorded(
            "CARGO_MANIFEST_PATH",
            root_relative_manifest_path_value(client_env, key_root_path),
        ),
        clippy_conf_dir: matches_recorded(
            "CLIPPY_CONF_DIR",
            root_relative_clippy_conf_dir_value(client_env, key_root_path),
        ),
    }
}

/// Physical env-dep paths to replay into a cached rustc dep-info file on hit.
/// Absent proof never authorizes any dep-info transformation.
pub(super) fn certified_rustc_dep_info(
    state: &SharedState,
    context_key: &ContextKey,
    client_env: Option<&[(String, String)]>,
    source_path: &Path,
) -> Option<CertifiedRustcDepInfo> {
    let recorded = recorded_root_relative_env_deps(state, context_key, client_env);
    let out_dir = if recorded.out_dir.is_some() {
        rustc_env_dep_value(client_env, "OUT_DIR").map(|path| CertifiedOutDir {
            path: path.to_owned(),
            generated_name: None,
        })
    } else {
        certified_rustc_out_dir_from_certificate(state, context_key, client_env, source_path)
    };
    let manifest_dir = recorded
        .manifest_dir
        .is_some()
        .then(|| rustc_env_dep_value(client_env, "CARGO_MANIFEST_DIR").map(str::to_owned))
        .flatten();
    let manifest_path = recorded
        .manifest_path
        .is_some()
        .then(|| rustc_env_dep_value(client_env, "CARGO_MANIFEST_PATH").map(str::to_owned))
        .flatten();
    let info = CertifiedRustcDepInfo {
        out_dir,
        manifest_dir,
        manifest_path,
    };
    (!info.is_empty()).then_some(info)
}

/// Determine whether a newly compiled artifact is bound to a single physical
/// checkout (and therefore quarantined to its Exclusive Full-Repo-Path
/// Namespace for stale-checkout GC and shared-tier exclusion,
/// forge-ci/soldr#4536).
///
/// Relocatable artifacts return `None` so they stay in the shared portable
/// store with zero payload duplication.
pub(super) fn artifact_exclusive_repo_root(
    worktree_bound: bool,
    is_rustc: bool,
    checkout_root: &NormalizedPath,
    env_dep_key_root: Option<&NormalizedPath>,
    rustc_env_dep_values: &[(String, Option<String>)],
) -> Option<NormalizedPath> {
    if worktree_bound {
        return Some(checkout_root.clone());
    }
    if !is_rustc {
        return None;
    }
    // Without path remapping, rustc embeds physical paths under checkout_root.
    if env_dep_key_root.is_none() {
        return Some(checkout_root.clone());
    }
    // Any rustc env-dep that kept a physical path under checkout_root (such as
    // `env!("CARGO_MANIFEST_DIR")` or `env!("OUT_DIR")` when
    // `outputs_omit_text` was false) binds this artifact to the checkout.
    let root_path = checkout_root.as_path();
    for (name, value) in rustc_env_dep_values {
        let Some(value) = value.as_deref() else {
            continue;
        };
        if value.starts_with("zccache:") {
            continue;
        }
        let path = Path::new(value);
        if !path.is_absolute() {
            continue;
        }
        let normalized = NormalizedPath::new(path);
        if normalized.as_path().starts_with(root_path) {
            return Some(checkout_root.clone());
        }
        if name == "OUT_DIR" {
            return Some(normalized);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, bytes: &[u8]) {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("directory");
        std::fs::write(path, bytes).expect("fixture file");
    }

    fn output(path: &Path, bytes: &[u8]) -> RustcOutputFile {
        write(path, bytes);
        RustcOutputFile {
            name: path.file_name().unwrap().to_string_lossy().into_owned(),
            path: NormalizedPath::new(path),
            size: bytes.len() as u64,
        }
    }

    #[test]
    fn include_only_manifest_dir_and_path_are_root_relative_across_worktrees() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut dir_values = Vec::new();
        let mut path_values = Vec::new();
        for name in ["worktree-a", "worktree-b"] {
            let root = temp.path().join(name);
            let crate_dir = root.join("crates/demo");
            let manifest_path = crate_dir.join("Cargo.toml");
            let rlib = output(
                &root.join("target/debug/deps/libdemo.rlib"),
                b"compiled bytes with data.txt content only",
            );
            let depinfo = output(
                &root.join("target/debug/deps/demo.d"),
                format!(
                    "# env-dep:CARGO_MANIFEST_DIR={}\n# env-dep:CARGO_MANIFEST_PATH={}\n",
                    crate_dir.display(),
                    manifest_path.display()
                )
                .as_bytes(),
            );
            let env = vec![
                ("ZCCACHE_PATH_REMAP".to_string(), "auto".to_string()),
                (
                    "CARGO_MANIFEST_DIR".to_string(),
                    crate_dir.to_string_lossy().into_owned(),
                ),
                (
                    "CARGO_MANIFEST_PATH".to_string(),
                    manifest_path.to_string_lossy().into_owned(),
                ),
            ];
            let outputs = [rlib, depinfo];
            dir_values.push(rustc_env_dep_store_value(
                Some(&env),
                "CARGO_MANIFEST_DIR",
                &crate_dir.join("src/lib.rs"),
                &[],
                Some(&root),
                &outputs,
            ));
            path_values.push(rustc_env_dep_store_value(
                Some(&env),
                "CARGO_MANIFEST_PATH",
                &crate_dir.join("src/lib.rs"),
                &[],
                Some(&root),
                &outputs,
            ));
        }
        assert_eq!(dir_values[0], dir_values[1]);
        // Keys are case-folded off Linux (`normalize_for_key`), so the
        // expected token follows the same normalization as production.
        let key = |p: &str| crate::core::path::normalize_for_key(Path::new(p));
        assert_eq!(
            dir_values[0],
            Some(format!(
                "{ROOT_RELATIVE_MANIFEST_DIR_PREFIX}{}",
                key("crates/demo")
            ))
        );
        assert_eq!(path_values[0], path_values[1]);
        assert_eq!(
            path_values[0],
            Some(format!(
                "{ROOT_RELATIVE_MANIFEST_PATH_PREFIX}{}",
                key("crates/demo/Cargo.toml")
            ))
        );
    }

    #[test]
    fn root_package_manifest_dir_uses_dot_relative_token() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("repo");
        let rlib = output(&root.join("target/libroot.rlib"), b"portable bytes");
        let env = vec![
            ("ZCCACHE_PATH_REMAP".to_string(), "auto".to_string()),
            (
                "CARGO_MANIFEST_DIR".to_string(),
                root.to_string_lossy().into_owned(),
            ),
        ];
        let value = rustc_env_dep_store_value(
            Some(&env),
            "CARGO_MANIFEST_DIR",
            &root.join("src/lib.rs"),
            &[],
            Some(&root),
            &[rlib],
        );
        assert_eq!(
            value.as_deref(),
            Some("zccache:root-relative-manifest-dir:v1:.")
        );
    }

    #[test]
    fn embedded_manifest_dir_and_path_keep_physical_values() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("worktree-a");
        let manifest_path = root.join("Cargo.toml");
        let rlib = output(
            &root.join("target/libembed.rlib"),
            format!("dir={} path={}", root.display(), manifest_path.display()).as_bytes(),
        );
        let env = vec![
            ("ZCCACHE_PATH_REMAP".to_string(), "auto".to_string()),
            (
                "CARGO_MANIFEST_DIR".to_string(),
                root.to_string_lossy().into_owned(),
            ),
            (
                "CARGO_MANIFEST_PATH".to_string(),
                manifest_path.to_string_lossy().into_owned(),
            ),
        ];
        assert_eq!(
            rustc_env_dep_store_value(
                Some(&env),
                "CARGO_MANIFEST_DIR",
                &root.join("src/lib.rs"),
                &[],
                Some(&root),
                std::slice::from_ref(&rlib),
            )
            .as_deref(),
            Some(root.to_str().unwrap())
        );
        assert_eq!(
            rustc_env_dep_store_value(
                Some(&env),
                "CARGO_MANIFEST_PATH",
                &root.join("src/lib.rs"),
                &[],
                Some(&root),
                std::slice::from_ref(&rlib),
            )
            .as_deref(),
            Some(manifest_path.to_str().unwrap())
        );
    }

    #[test]
    fn manifest_env_portability_fails_closed_without_remap_or_root() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("worktree-a");
        let elsewhere = temp.path().join("other");
        let rlib = output(&root.join("target/libdemo.rlib"), b"clean");
        let physical = Some(root.to_string_lossy().into_owned());

        let remap_off = vec![(
            "CARGO_MANIFEST_DIR".to_string(),
            root.to_string_lossy().into_owned(),
        )];
        assert_eq!(
            rustc_env_dep_store_value(
                Some(&remap_off),
                "CARGO_MANIFEST_DIR",
                &root.join("src/lib.rs"),
                &[],
                Some(&root),
                std::slice::from_ref(&rlib),
            ),
            physical
        );

        let remap_on = vec![
            ("ZCCACHE_PATH_REMAP".to_string(), "auto".to_string()),
            (
                "CARGO_MANIFEST_DIR".to_string(),
                root.to_string_lossy().into_owned(),
            ),
        ];
        assert_eq!(
            rustc_env_dep_store_value(
                Some(&remap_on),
                "CARGO_MANIFEST_DIR",
                &root.join("src/lib.rs"),
                &[],
                Some(&elsewhere),
                std::slice::from_ref(&rlib),
            ),
            physical
        );
    }

    #[test]
    fn rehydrate_rustc_env_dep_depfile_rebases_manifest_dir_and_path_without_touching_other_comments(
    ) {
        let temp = tempfile::tempdir().expect("tempdir");
        let worktree_a = temp.path().join("wt-a");
        let worktree_b = temp.path().join("wt-b");
        let depfile = temp.path().join("demo.d");
        let original = format!(
            "{out}: {a_src} {a_data} {a_toml}\n\n\
             {a_src}:\n\
             {a_data}:\n\
             {a_toml}:\n\
             # env-dep:CARGO_MANIFEST_DIR={a_dir}\n\
             # env-dep:CARGO_MANIFEST_PATH={a_toml_env}\n\
             # env-dep:OUT_DIR={a_out}\n",
            out = worktree_b.join("target/libdemo.rlib").display(),
            a_src = worktree_a.join("src/lib.rs").display(),
            a_data = worktree_a.join("data.txt").display(),
            a_toml = worktree_a.join("Cargo.toml").display(),
            a_toml_env =
                escape_rustc_env_dep_value(&worktree_a.join("Cargo.toml").to_string_lossy()),
            a_dir = escape_rustc_env_dep_value(&worktree_a.to_string_lossy()),
            a_out = escape_rustc_env_dep_value(
                &worktree_a.join("target/build/demo/out").to_string_lossy()
            ),
        );
        std::fs::write(&depfile, &original).expect("write depfile");

        rehydrate_rustc_env_dep_depfile(&depfile, "CARGO_MANIFEST_DIR", &worktree_b, true)
            .expect("rebase CARGO_MANIFEST_DIR");
        let after_dir = std::fs::read_to_string(&depfile).expect("read depfile");
        assert!(after_dir.contains(&format!(
            "# env-dep:CARGO_MANIFEST_DIR={}",
            escape_rustc_env_dep_value(&worktree_b.to_string_lossy())
        )));
        assert!(after_dir.contains(&worktree_b.join("data.txt").to_string_lossy().into_owned()));
        // Other `# env-dep:` comment lines must not be mutated by CARGO_MANIFEST_DIR rebase.
        assert!(after_dir.contains(&format!(
            "# env-dep:CARGO_MANIFEST_PATH={}",
            escape_rustc_env_dep_value(&worktree_a.join("Cargo.toml").to_string_lossy())
        )));
        assert!(after_dir.contains(&format!(
            "# env-dep:OUT_DIR={}",
            escape_rustc_env_dep_value(&worktree_a.join("target/build/demo/out").to_string_lossy())
        )));

        rehydrate_rustc_env_dep_depfile(
            &depfile,
            "CARGO_MANIFEST_PATH",
            &worktree_b.join("Cargo.toml"),
            false,
        )
        .expect("rebase CARGO_MANIFEST_PATH");
        let after_both = std::fs::read_to_string(&depfile).expect("read depfile");
        assert!(after_both.contains(&format!(
            "# env-dep:CARGO_MANIFEST_PATH={}",
            escape_rustc_env_dep_value(&worktree_b.join("Cargo.toml").to_string_lossy())
        )));
    }

    #[test]
    fn clippy_conf_dir_is_root_relative_and_tracks_clippy_toml_contents() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut tokens = Vec::new();
        for name in ["worktree-a", "worktree-b"] {
            let root = temp.path().join(name);
            let conf_dir = root.join("config");
            write(&conf_dir.join("clippy.toml"), b"msrv = \"1.85\"\n");
            let rmeta = output(&root.join("target/libdemo.rmeta"), b"portable clippy bytes");
            let env = vec![
                ("ZCCACHE_PATH_REMAP".to_string(), "auto".to_string()),
                (
                    "CLIPPY_CONF_DIR".to_string(),
                    conf_dir.to_string_lossy().into_owned(),
                ),
            ];
            let store_val = rustc_env_dep_store_value(
                Some(&env),
                "CLIPPY_CONF_DIR",
                &root.join("src/lib.rs"),
                &[],
                Some(&root),
                &[rmeta],
            );
            tokens.push((root, conf_dir, env, store_val));
        }
        assert_eq!(
            tokens[0].3, tokens[1].3,
            "identical CLIPPY_CONF_DIR contents across worktrees must share one store token"
        );
        assert!(
            tokens[0]
                .3
                .as_deref()
                .is_some_and(|v| v.starts_with(ROOT_RELATIVE_CLIPPY_CONF_DIR_PREFIX)),
            "expected portable clippy token, got {:?}",
            tokens[0].3
        );

        let recorded = RecordedRootRelativeEnvDeps {
            clippy_conf_dir: tokens[1].3.clone(),
            ..RecordedRootRelativeEnvDeps::default()
        };
        assert_eq!(
            rustc_env_dep_lookup_value(
                &recorded,
                Some(&tokens[1].2),
                "CLIPPY_CONF_DIR",
                &tokens[1].0.join("src/lib.rs"),
                &[],
            ),
            tokens[0].3
        );

        // Editing clippy.toml must invalidate the token.
        write(&tokens[1].1.join("clippy.toml"), b"msrv = \"1.86\"\n");
        let modified = root_relative_clippy_conf_dir_value(Some(&tokens[1].2), Some(&tokens[1].0));
        assert_ne!(modified, tokens[0].3);
    }

    /// `A4-11`: on a `T1-3` shared external crate whose `ContextEntry.key_root`
    /// is frozen at Worktree A, Worktree B's lookup must rebase `CLIPPY_CONF_DIR`
    /// against Worktree B's own `request_key_root` rather than Worktree A's.
    #[tokio::test]
    async fn shared_external_crate_uses_request_key_root_instead_of_frozen_entry_root() {
        let temp = tempfile::tempdir().expect("tempdir");
        let server = crate::daemon::server::tests::bind_isolated_server(temp.path());
        let state = server.state.as_ref();

        let wt_a = temp.path().join("wt-a");
        let wt_b = temp.path().join("wt-b");
        write(&wt_a.join("clippy.toml"), b"msrv = \"1.85\"\n");
        write(&wt_b.join("clippy.toml"), b"msrv = \"1.85\"\n");

        let env_a = vec![
            ("ZCCACHE_PATH_REMAP".to_string(), "auto".to_string()),
            (
                "CLIPPY_CONF_DIR".to_string(),
                wt_a.to_string_lossy().into_owned(),
            ),
        ];
        let env_b = vec![
            ("ZCCACHE_PATH_REMAP".to_string(), "auto".to_string()),
            (
                "CLIPPY_CONF_DIR".to_string(),
                wt_b.to_string_lossy().into_owned(),
            ),
        ];
        let token_a = root_relative_clippy_conf_dir_value(Some(&env_a), Some(&wt_a))
            .expect("worktree A portable clippy token");
        let token_hash = crate::depgraph::hash_env_dep_value(Some(&token_a));

        // Register a shared external registry crate under Worktree A (freezing entry.key_root = wt_a).
        let ext_src = temp.path().join("cargo-registry/serde/src/lib.rs");
        write(&ext_src, b"pub fn serde() {}\n");
        let logical = ContextKey::from_raw([0xb1; 32]);
        let ctx = CompileContext {
            source_file: NormalizedPath::new(&ext_src),
            include_search: Default::default(),
            defines: Vec::new(),
            undefines: Vec::new(),
            flags: Vec::new(),
            force_includes: Vec::new(),
            unknown_flags: Vec::new(),
            compiler_hash: crate::hash::hash_bytes(b"clippy-a411"),
        };
        let reg_a = state
            .dep_graph
            .load()
            .register_rustc_with_key_and_root_result(
                logical,
                ctx,
                Some(NormalizedPath::new(&wt_a)),
                Vec::new(),
                None,
            );
        state
            .dep_graph
            .load()
            .set_rustc_env_deps(reg_a.map_key, vec![("CLIPPY_CONF_DIR".into(), token_hash)]);

        // Without request_key_root (frozen entry.key_root = wt_a), Worktree B fails strip_prefix.
        let frozen_lookup = recorded_root_relative_env_deps(state, &reg_a.map_key, Some(&env_b));
        assert!(frozen_lookup.clippy_conf_dir.is_none());

        // With Worktree B's active request_key_root, Worktree B matches the portable token!
        let active_lookup = recorded_root_relative_env_deps_for_root(
            state,
            &reg_a.map_key,
            Some(&env_b),
            Some(&wt_b),
        );
        assert_eq!(
            active_lookup.clippy_conf_dir.as_deref(),
            Some(token_a.as_str())
        );
    }
}
