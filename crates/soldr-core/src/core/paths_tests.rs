use super::*;

#[test]
fn scoped_paths_move_every_writable_path_under_the_scope_root() {
    let base = SoldrPaths::from_env_root_and_home(
        Some(PathBuf::from("/srv/soldr")),
        Ok(PathBuf::from("/home/u/.soldr")),
    )
    .unwrap();
    assert_eq!(base.pinned_bin, Path::new("/home/u/.soldr/bin"));
    assert_eq!(
        base.toolchain_store,
        Path::new("/home/u/.soldr/toolchain-store")
    );
    assert_eq!(base.shared_tools_root, Path::new("/home/u/.soldr"));
    assert_eq!(
        base.default_extract_cache_dir(),
        Path::new("/home/u/.soldr/proxy/trees")
    );
    let scope = crate::core::scope::ScopeId::sanitize("job-1").unwrap();
    let scoped = base.scoped(&scope);
    let root = Path::new("/srv/soldr/scopes/job-1");
    assert_eq!(scoped.root, root);
    assert_eq!(scoped.bin, root.join("bin"));
    assert_eq!(scoped.pinned_bin, root.join("bin"));
    assert_eq!(
        scoped.toolchain_store,
        root.join("toolchain-store"),
        "scoped runs must isolate writable toolchain_store under the scope root"
    );
    assert_eq!(
        scoped.shared_tools_root, root,
        "scoped runs must isolate shared_tools_root under the scope root"
    );
    assert_eq!(
        scoped.default_extract_cache_dir(),
        Path::new("/srv/soldr/proxy/trees"),
        "scoped extract cache must stay under caller's SOLDR_CACHE_DIR, never $HOME/.soldr"
    );
    assert_eq!(scoped.cache, root.join("cache"));
    assert_eq!(scoped.config_file, root.join("config.toml"));
    assert_eq!(scoped.scoped(&scope).root, root);
    assert_eq!(
        scoped.scoped(&scope).toolchain_store,
        root.join("toolchain-store")
    );
    assert_eq!(scoped.scoped(&scope).shared_tools_root, root);
}

#[test]
fn test_paths() {
    let paths = SoldrPaths::from_env_values(None, None).unwrap();
    // soldr#1597 Phase 1: the test binary is always a dev build, so
    // this resolves to the dev-default root, not the official one.
    assert!(paths.root.ends_with(default_home_dir_name()));
    assert!(paths.bin.ends_with("bin"));
    assert!(paths.cache.ends_with("cache"));
    assert!(paths.toolchain_store.ends_with("toolchain-store"));
}

#[test]
fn pinned_bin_survives_soldr_cache_dir_override() {
    // Issue #426: SOLDR_CACHE_DIR overrides the install root (and bin/
    // and cache/ along with it), but the pin must keep living at the
    // home-anchored ~/.soldr/bin/ so a pin registered against the
    // default cache dir stays visible to builds that re-root the cache.
    //
    // We exercise `from_env_root_and_home` directly so the test
    // doesn't have to mutate HOME / USERPROFILE — that would race with
    // every other case in this binary that reads them.
    let home_root = PathBuf::from("/synthetic-home/.soldr");
    let env_root = PathBuf::from("/synthetic-cache-dir");
    let paths =
        SoldrPaths::from_env_root_and_home(Some(env_root.clone()), Ok(home_root.clone())).unwrap();

    assert_eq!(paths.root, env_root, "root follows SOLDR_CACHE_DIR");
    assert_eq!(
        paths.bin,
        env_root.join("bin"),
        "bin/ follows SOLDR_CACHE_DIR (managed binaries stay per-cache-dir)"
    );
    assert_eq!(
        paths.pinned_bin,
        home_root.join("bin"),
        "pinned_bin stays at $HOME/.soldr/bin/ regardless of SOLDR_CACHE_DIR"
    );
    assert_ne!(
        paths.bin, paths.pinned_bin,
        "the whole point of the fix: bin and pinned_bin diverge under env override"
    );
}

#[test]
fn every_build_defaults_to_the_soldr_root() {
    // Dev and release builds share `~/.soldr`; daemon generations are
    // isolated by image hash, not by a second root.
    assert_eq!(default_home_dir_name(), ".soldr");
}

#[test]
fn pinned_bin_equals_bin_when_no_cache_dir_override() {
    // No SOLDR_CACHE_DIR → root falls back to home → bin == pinned_bin.
    // No behavior change in the dominant case.
    let home_root = PathBuf::from("/synthetic-home/.soldr");
    let paths = SoldrPaths::from_env_root_and_home(None, Ok(home_root.clone())).unwrap();
    assert_eq!(paths.root, home_root);
    assert_eq!(paths.bin, home_root.join("bin"));
    assert_eq!(paths.pinned_bin, paths.bin);
}

#[test]
fn pinned_bin_falls_back_to_env_root_when_no_home_available() {
    // Headless sandbox case: SOLDR_CACHE_DIR set but no $HOME /
    // USERPROFILE. pinned_bin must NOT panic — it falls back to the
    // env-rooted bin/ (loses cross-SOLDR_CACHE_DIR survival, but
    // matches today's behavior so nothing regresses).
    let env_root = PathBuf::from("/sandbox/.soldr");
    let paths =
        SoldrPaths::from_env_root_and_home(Some(env_root.clone()), Err(SoldrError::NoHomeDir))
            .unwrap();
    assert_eq!(paths.pinned_bin, env_root.join("bin"));
    assert_eq!(paths.pinned_bin, paths.bin);
}

#[test]
fn pinned_bin_collapses_into_bin_with_synthetic_root() {
    // `SoldrPaths::with_root` is the test-construction path used by
    // integration tests. The pin dir must live inside the synthetic
    // root so test workspaces can register pins without escaping to
    // the host's home dir.
    let root = PathBuf::from("/tmp/synthetic-soldr-root");
    let paths = SoldrPaths::with_root(root.clone());
    assert_eq!(paths.bin, root.join("bin"));
    assert_eq!(paths.pinned_bin, paths.bin);
}

#[test]
fn toolchain_store_is_shared_across_different_soldr_cache_dir_roots() {
    let home_root = PathBuf::from("/synthetic-home/.soldr");
    let root_a = PathBuf::from("/synthetic-cache-a");
    let root_b = PathBuf::from("/synthetic-cache-b");

    let paths_a = SoldrPaths::from_env_root_and_home_with_store(
        Some(root_a.clone()),
        Ok(home_root.clone()),
        None,
    )
    .unwrap();
    let paths_b = SoldrPaths::from_env_root_and_home_with_store(
        Some(root_b.clone()),
        Ok(home_root.clone()),
        None,
    )
    .unwrap();

    assert_eq!(paths_a.root, root_a);
    assert_eq!(paths_b.root, root_b);
    assert_eq!(paths_a.toolchain_store, home_root.join("toolchain-store"));
    assert_eq!(paths_b.toolchain_store, home_root.join("toolchain-store"));
    assert_eq!(paths_a.toolchain_store, paths_b.toolchain_store);
}

#[test]
fn toolchain_store_honors_explicit_env_override() {
    let home_root = PathBuf::from("/synthetic-home/.soldr");
    let env_root = PathBuf::from("/synthetic-cache-dir");
    let explicit_store = PathBuf::from("/srv/shared/toolchain-store");

    let paths = SoldrPaths::from_env_root_and_home_with_store(
        Some(env_root),
        Ok(home_root),
        Some(explicit_store.clone()),
    )
    .unwrap();
    assert_eq!(paths.toolchain_store, explicit_store);

    // Override also applies when no home directory is available.
    let headless = SoldrPaths::from_env_root_and_home_with_store(
        Some(PathBuf::from("/sandbox/.soldr")),
        Err(SoldrError::NoHomeDir),
        Some(explicit_store.clone()),
    )
    .unwrap();
    assert_eq!(headless.toolchain_store, explicit_store);

    // Scoped paths isolate writable paths under `<root>/scopes/<id>/` (soldr#4308).
    let scope = crate::core::scope::ScopeId::sanitize("worker-42").unwrap();
    let scoped = paths.scoped(&scope);
    assert_eq!(scoped.toolchain_store, scoped.root.join("toolchain-store"));
}

#[test]
fn toolchain_store_ignores_empty_env_override() {
    let paths =
        SoldrPaths::from_env_values(Some(OsStr::new("/tmp/custom-cache")), Some(OsStr::new("")))
            .unwrap();
    assert!(
        paths.toolchain_store.ends_with("toolchain-store"),
        "empty SOLDR_TOOLCHAIN_STORE must fall back to default store path, got {}",
        paths.toolchain_store.display()
    );
    assert_ne!(paths.toolchain_store, Path::new(""));
}

#[test]
fn toolchain_store_falls_back_to_env_root_when_no_home_available() {
    let env_root = PathBuf::from("/sandbox/.soldr");
    let paths = SoldrPaths::from_env_root_and_home_with_store(
        Some(env_root.clone()),
        Err(SoldrError::NoHomeDir),
        None,
    )
    .unwrap();
    assert_eq!(paths.toolchain_store, env_root.join("toolchain-store"));
}

#[test]
fn toolchain_store_collapses_into_root_with_synthetic_root() {
    let root = PathBuf::from("/tmp/synthetic-soldr-root");
    let paths = SoldrPaths::with_root(root.clone());
    assert_eq!(paths.toolchain_store, root.join("toolchain-store"));
}

#[test]
fn shared_tools_root_is_shared_across_different_soldr_cache_dir_roots() {
    let home_root = PathBuf::from("/synthetic-home/.soldr");
    let root_a = PathBuf::from("/synthetic-cache-a");
    let root_b = PathBuf::from("/synthetic-cache-b");

    let paths_a = SoldrPaths::from_env_root_and_home_with_stores(
        Some(root_a.clone()),
        Ok(home_root.clone()),
        None,
        SharedToolsOverride::Default,
    )
    .unwrap();
    let paths_b = SoldrPaths::from_env_root_and_home_with_stores(
        Some(root_b.clone()),
        Ok(home_root.clone()),
        None,
        SharedToolsOverride::Default,
    )
    .unwrap();

    assert_eq!(paths_a.root, root_a);
    assert_eq!(paths_b.root, root_b);
    assert_eq!(paths_a.shared_tools_root, home_root);
    assert_eq!(paths_b.shared_tools_root, home_root);
    assert_eq!(
        paths_a.default_extract_cache_dir(),
        home_root.join("proxy/trees")
    );
    assert_eq!(
        paths_b.default_extract_cache_dir(),
        home_root.join("proxy/trees")
    );
}

#[test]
fn shared_tools_root_honors_explicit_env_override_and_opt_out() {
    let home_root = PathBuf::from("/synthetic-home/.soldr");
    let env_root = PathBuf::from("/synthetic-cache-dir");
    let explicit = PathBuf::from("/srv/shared-tools");

    let paths = SoldrPaths::from_env_root_and_home_with_stores(
        Some(env_root.clone()),
        Ok(home_root.clone()),
        None,
        shared_tools_override_from_env(Some(explicit.as_os_str())),
    )
    .unwrap();
    assert_eq!(paths.shared_tools_root, explicit);
    assert_eq!(
        paths.default_extract_cache_dir(),
        explicit.join("proxy/trees")
    );

    // Override also applies when no home directory is available.
    let headless = SoldrPaths::from_env_root_and_home_with_stores(
        Some(PathBuf::from("/sandbox/.soldr")),
        Err(SoldrError::NoHomeDir),
        None,
        shared_tools_override_from_env(Some(explicit.as_os_str())),
    )
    .unwrap();
    assert_eq!(headless.shared_tools_root, explicit);

    // `off`, `OFF`, and `0` disable host-level sharing and collapse to `root`.
    for opt_out in ["off", "OFF", "0"] {
        let disabled = SoldrPaths::from_env_root_and_home_with_stores(
            Some(env_root.clone()),
            Ok(home_root.clone()),
            None,
            shared_tools_override_from_env(Some(OsStr::new(opt_out))),
        )
        .unwrap();
        assert_eq!(
            disabled.shared_tools_root, env_root,
            "SOLDR_SHARED_TOOLS_DIR={opt_out} must collapse to root"
        );
        assert_eq!(
            disabled.default_extract_cache_dir(),
            env_root.join("proxy/trees")
        );
    }

    // Empty override falls back to home-anchored default.
    let empty = SoldrPaths::from_env_values_with_shared(
        Some(OsStr::new("/tmp/custom-cache")),
        None,
        Some(OsStr::new("")),
    )
    .unwrap();
    assert_ne!(empty.shared_tools_root, Path::new(""));

    // Scoped paths collapse shared_tools_root under `<root>/scopes/<id>/` even
    // when an explicit override was set on the unscoped base (soldr#4308).
    let scope = crate::core::scope::ScopeId::sanitize("worker-42").unwrap();
    let scoped = paths.scoped(&scope);
    assert_eq!(scoped.shared_tools_root, scoped.root);
    assert_eq!(
        scoped.default_extract_cache_dir(),
        env_root.join("proxy/trees")
    );
}

#[test]
fn shared_tools_root_falls_back_to_env_root_when_no_home_available() {
    let env_root = PathBuf::from("/sandbox/.soldr");
    let paths = SoldrPaths::from_env_root_and_home_with_stores(
        Some(env_root.clone()),
        Err(SoldrError::NoHomeDir),
        None,
        SharedToolsOverride::Default,
    )
    .unwrap();
    assert_eq!(paths.shared_tools_root, env_root);
    assert_eq!(
        paths.default_extract_cache_dir(),
        env_root.join("proxy/trees")
    );
}

#[test]
fn shared_tools_root_collapses_into_root_with_synthetic_root() {
    let root = PathBuf::from("/tmp/synthetic-soldr-root");
    let paths = SoldrPaths::with_root(root.clone());
    assert_eq!(paths.shared_tools_root, root);
    assert_eq!(paths.default_extract_cache_dir(), root.join("proxy/trees"));
}

#[test]
fn auto_gc_config_default_round_trip() {
    let cfg: SoldrConfig = toml::from_str("[auto_gc]\n").unwrap();
    assert_eq!(cfg.auto_gc, AutoGcConfig::default());
    assert!(cfg.auto_gc.enabled);
    assert_eq!(cfg.auto_gc.trigger_free_gb, 20);
    assert_eq!(cfg.auto_gc.target_free_gb, 30);
    assert_eq!(cfg.auto_gc.trigger_free_percent, None);
    assert_eq!(cfg.auto_gc.target_free_percent, None);
    assert_eq!(cfg.auto_gc.min_age_secs, 3600);
    assert_eq!(cfg.auto_gc.stale_target_days, 3);
}

#[test]
fn global_registration_home_root_only_applies_to_unscoped_private_env_roots() {
    let home_root = PathBuf::from("/synthetic-home/.soldr");
    let private_root = PathBuf::from("/work/repo/.git/private-cache");

    let private = SoldrPaths::from_env_root_and_home_with_store(
        Some(private_root.clone()),
        Ok(home_root.clone()),
        None,
    )
    .unwrap();
    assert_eq!(
        private.global_registration_home_root(),
        Some(home_root.as_path()),
        "unscoped private SOLDR_CACHE_DIR must expose home root for global registration"
    );

    let scope = crate::core::scope::ScopeId::sanitize("job-1").unwrap();
    let scoped = private.scoped(&scope);
    assert_eq!(
        scoped.global_registration_home_root(),
        None,
        "scoped roots must never register into ~/.soldr"
    );

    let default =
        SoldrPaths::from_env_root_and_home_with_store(None, Ok(home_root.clone()), None).unwrap();
    assert_eq!(
        default.global_registration_home_root(),
        None,
        "default ~/.soldr root is not a private root"
    );

    let same_as_home =
        SoldrPaths::from_env_root_and_home_with_store(Some(home_root.clone()), Ok(home_root), None)
            .unwrap();
    assert_eq!(
        same_as_home.global_registration_home_root(),
        None,
        "SOLDR_CACHE_DIR matching ~/.soldr is not a private root"
    );

    let synthetic = SoldrPaths::with_root(private_root);
    assert_eq!(
        synthetic.global_registration_home_root(),
        None,
        "SoldrPaths::with_root must never register into ~/.soldr"
    );
}

#[test]
fn auto_gc_percentage_overrides_parse_and_reject_negative_values() {
    let cfg: SoldrConfig =
        toml::from_str("[auto_gc]\ntrigger_free_percent = 0\ntarget_free_percent = 15\n").unwrap();
    assert_eq!(cfg.auto_gc.trigger_free_percent, Some(0));
    assert_eq!(cfg.auto_gc.target_free_percent, Some(15));
    assert!(toml::from_str::<SoldrConfig>("[auto_gc]\ntrigger_free_percent = -1\n").is_err());
}

#[test]
fn install_config_defaults_and_custom_values_parse() {
    // soldr#2310: [install] defaults to 2-day TTL / 5 GiB soft cap.
    let empty: SoldrConfig = toml::from_str("").unwrap();
    assert_eq!(empty.install, InstallConfig::default());
    assert_eq!(empty.install.source_ttl_days, 2);
    assert_eq!(empty.install.source_max_gb, 5);

    let custom: SoldrConfig =
        toml::from_str("[install]\nsource_ttl_days = 7\nsource_max_gb = 20\n").unwrap();
    assert_eq!(custom.install.source_ttl_days, 7);
    assert_eq!(custom.install.source_max_gb, 20);

    // Unknown keys are rejected (deny_unknown_fields).
    assert!(toml::from_str::<SoldrConfig>("[install]\nbogus = 1\n").is_err());
}

#[test]
fn auto_gc_config_custom_values_parse() {
    let toml_text = r#"
[auto_gc]
enabled = false
trigger_free_gb = 10
target_free_gb = 50
min_age_secs = 7200
"#;
    let cfg: SoldrConfig = toml::from_str(toml_text).unwrap();
    assert!(!cfg.auto_gc.enabled);
    assert_eq!(cfg.auto_gc.trigger_free_gb, 10);
    assert_eq!(cfg.auto_gc.target_free_gb, 50);
    assert_eq!(cfg.auto_gc.min_age_secs, 7200);
}

#[test]
fn missing_auto_gc_section_uses_defaults() {
    let cfg: SoldrConfig = toml::from_str("").unwrap();
    assert_eq!(cfg.auto_gc, AutoGcConfig::default());
}

#[test]
fn pins_section_parses_tool_versions() {
    let toml_text = r#"
[pins]
zccache = "1.12.5"
crgx    = "0.1.0"
"#;
    let cfg: SoldrConfig = toml::from_str(toml_text).unwrap();
    assert_eq!(cfg.pins.pin_for("zccache"), Some("1.12.5"));
    assert_eq!(cfg.pins.pin_for("crgx"), Some("0.1.0"));
    assert_eq!(cfg.pins.pin_for("unpinned-tool"), None);
}

#[test]
fn pins_empty_pin_string_is_treated_as_unpinned() {
    let toml_text = r#"
[pins]
zccache = ""
"#;
    let cfg: SoldrConfig = toml::from_str(toml_text).unwrap();
    assert_eq!(cfg.pins.pin_for("zccache"), None);
}

#[test]
fn missing_pins_section_uses_defaults() {
    let cfg: SoldrConfig = toml::from_str("").unwrap();
    assert!(cfg.pins.is_empty());
    assert_eq!(cfg.pins.pin_for("zccache"), None);
}

#[test]
fn soldr_root_override_uses_env_path() {
    let root = soldr_root_from_env_var(Some(OsStr::new("C:\\temp\\soldr-cache-root")))
        .unwrap()
        .unwrap();
    assert_eq!(root, PathBuf::from("C:\\temp\\soldr-cache-root"));
}

#[test]
fn soldr_root_override_ignores_empty_env() {
    assert!(soldr_root_from_env_var(Some(OsStr::new(""))).is_none());
}

// ---------------------------------------------------------------------
// Per-version layout helpers (zackees/soldr#743 Phase A).
//
// Tests covering the just-added accessors. Per-test timeouts come from
// cargo-nextest (`.config/nextest.toml`), not from anything declared here.
// ---------------------------------------------------------------------

#[test]
fn managed_shim_version_matches_cargo_pkg_version() {
    // The const exists so callers can refer to it without duplicating
    // the version string. If anyone changes its source away from
    // `env!("CARGO_PKG_VERSION")`, this guard fires.
    assert_eq!(
        MANAGED_SHIM_VERSION,
        env!("CARGO_PKG_VERSION"),
        "MANAGED_SHIM_VERSION must equal the workspace package version"
    );
}

#[test]
fn versioned_root_appends_v_prefix_and_pkg_version() {
    let root = PathBuf::from("/tmp/synthetic-versioned-root");
    let paths = SoldrPaths::with_root(root.clone());
    let v_root = paths.versioned_root();

    let expected_leaf = format!("v{}", MANAGED_SHIM_VERSION);
    assert_eq!(
        v_root,
        root.join(&expected_leaf),
        "versioned_root must be <root>/v<MANAGED_SHIM_VERSION>"
    );
    assert!(
        v_root.starts_with(&root),
        "versioned_root must live under root: {} not under {}",
        v_root.display(),
        root.display()
    );
    assert_eq!(
        v_root.file_name().and_then(|s| s.to_str()),
        Some(expected_leaf.as_str()),
        "versioned_root leaf must be `v<MANAGED_SHIM_VERSION>`"
    );
}

#[test]
fn versioned_shims_dir_is_under_versioned_root() {
    let root = PathBuf::from("/tmp/synthetic-versioned-shims");
    let paths = SoldrPaths::with_root(root.clone());

    let v_root = paths.versioned_root();
    let shims = paths.versioned_shims_dir();

    assert_eq!(
        shims.parent(),
        Some(v_root.as_path()),
        "versioned_shims_dir parent must be versioned_root"
    );
    assert_eq!(
        shims.file_name().and_then(|s| s.to_str()),
        Some("shims"),
        "versioned_shims_dir leaf must be `shims`"
    );
    assert!(
        shims.starts_with(&v_root),
        "versioned_shims_dir must live under versioned_root"
    );
}

#[test]
fn config_load_distinguishes_missing_and_invalid() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let missing = temp.path().join("missing.toml");
    assert!(SoldrConfig::load(&missing).unwrap().auto_gc.enabled);

    let malformed = temp.path().join("malformed.toml");
    std::fs::write(&malformed, "[auto_gc\nenabled = true").unwrap();
    assert!(matches!(
        SoldrConfig::load(&malformed),
        Err(SoldrConfigLoadError::Parse { .. })
    ));

    let unreadable = temp.path().join("directory");
    std::fs::create_dir_all(&unreadable).unwrap();
    assert!(matches!(
        SoldrConfig::load(&unreadable),
        Err(SoldrConfigLoadError::Read { .. })
    ));
}

#[test]
fn config_load_rejects_unknown_destructive_fields() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    for (name, text) in [
        (
            "gc.toml",
            "[gc]\nallowlist_roots = [\"/tmp\"]\nunknown = true\n",
        ),
        ("auto.toml", "[auto_gc]\nenabled = true\nunknown = true\n"),
        ("cook.toml", "[cook]\nauto_hydrate = true\nunknown = true\n"),
        ("prune.toml", "[prune]\nenabled = true\nunknown = true\n"),
    ] {
        let path = temp.path().join(name);
        std::fs::write(&path, text).unwrap();
        assert!(
            SoldrConfig::load(&path).is_err(),
            "{name} should reject unknown fields"
        );
    }
}

// ---------------------------------------------------------------------
// Nested SOLDR_CACHE_DIR guard (soldr#4745).
// ---------------------------------------------------------------------

#[test]
fn rejects_soldr_cache_dir_pointing_to_home_root_cache() {
    let home_root = PathBuf::from("/synthetic-home/.soldr");
    for candidate in [
        home_root.join("cache"),
        PathBuf::from("/synthetic-home/.soldr/cache/"),
        PathBuf::from("/synthetic-home/.soldr/cache/."),
        PathBuf::from("/synthetic-home/.soldr/sub/../cache"),
    ] {
        let error = match SoldrPaths::from_env_root_and_home(
            Some(candidate.clone()),
            Ok(home_root.clone()),
        ) {
            Ok(paths) => panic!(
                "SOLDR_CACHE_DIR={} must be rejected, got root {}",
                candidate.display(),
                paths.root.display()
            ),
            Err(error) => error,
        };
        let message = error.to_string();
        assert!(
            message.contains("SOLDR_CACHE_DIR"),
            "error must name SOLDR_CACHE_DIR: {message}"
        );
        assert!(
            message.contains(&home_root.display().to_string()),
            "error must name parent soldr root {}: {message}",
            home_root.display()
        );
    }

    // Pointing at the home root itself (or resolving back to it via `..`) still succeeds.
    let direct =
        SoldrPaths::from_env_root_and_home(Some(home_root.clone()), Ok(home_root.clone())).unwrap();
    assert_eq!(direct.root, home_root);

    let normalized_back = SoldrPaths::from_env_root_and_home(
        Some(PathBuf::from("/synthetic-home/.soldr/cache/..")),
        Ok(home_root.clone()),
    )
    .unwrap();
    assert_eq!(
        normalized_back.root,
        Path::new("/synthetic-home/.soldr/cache/..")
    );
}

#[test]
fn rejects_soldr_cache_dir_pointing_to_existing_soldr_root_cache_subdir() {
    let unrelated_home = PathBuf::from("/synthetic-home/.soldr");
    let markers: &[(&str, bool)] = &[
        ("state.sqlite3", false),
        ("build-leases", true),
        ("config.toml", false),
        ("root-owner.lock", false),
        ("v0.9.64", true),
    ];

    for (marker, is_dir) in markers {
        let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let existing_root = temp.path().join("custom-soldr");
        std::fs::create_dir_all(&existing_root).unwrap();
        let marker_path = existing_root.join(marker);
        if *is_dir {
            std::fs::create_dir_all(&marker_path).unwrap();
        } else {
            std::fs::write(&marker_path, "").unwrap();
        }
        let nested_cache = existing_root.join("cache");

        // Rejected both when home_root is unrelated and in headless mode (NoHomeDir).
        for home_root in [Ok(unrelated_home.clone()), Err(SoldrError::NoHomeDir)] {
            let error =
                match SoldrPaths::from_env_root_and_home(Some(nested_cache.clone()), home_root) {
                    Ok(paths) => panic!(
                        "marker {marker} must reject SOLDR_CACHE_DIR={}, got {}",
                        nested_cache.display(),
                        paths.root.display()
                    ),
                    Err(error) => error,
                };
            let message = error.to_string();
            assert!(
                message.contains("SOLDR_CACHE_DIR"),
                "marker {marker}: error must name SOLDR_CACHE_DIR: {message}"
            );
            assert!(
                message.contains(&existing_root.display().to_string()),
                "marker {marker}: error must name parent root {}: {message}",
                existing_root.display()
            );
        }
    }
}

#[test]
fn rejects_symlinked_soldr_cache_dir_pointing_to_home_root_cache() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let real_home = temp.path().join("real-home");
    let home_root = real_home.join(".soldr");
    std::fs::create_dir_all(&home_root).unwrap();

    let link_home = temp.path().join("link-home");
    if crate::platform::fs::links::create(&real_home.to_string_lossy(), &link_home, true).is_err() {
        // Windows without Developer Mode / symlink privilege cannot create directory symlinks.
        return;
    }

    let symlinked_cache = link_home.join(".soldr").join("cache");
    let error =
        match SoldrPaths::from_env_root_and_home(Some(symlinked_cache), Ok(home_root.clone())) {
            Ok(paths) => panic!(
                "symlinked home cache must be rejected, got {}",
                paths.root.display()
            ),
            Err(error) => error,
        };
    let message = error.to_string();
    assert!(
        message.contains(&home_root.display().to_string()),
        "error must name home soldr root {}: {message}",
        home_root.display()
    );
}

#[test]
fn allows_soldr_cache_dir_named_cache_when_parent_is_not_a_soldr_root() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let unrelated_parent = temp.path().join("scratch");
    std::fs::create_dir_all(unrelated_parent.join("vendor")).unwrap();
    std::fs::create_dir_all(unrelated_parent.join("v1")).unwrap();
    std::fs::write(unrelated_parent.join("notes.txt"), "unrelated").unwrap();

    let cache_dir = unrelated_parent.join("cache");
    let home_root = temp.path().join("home").join(".soldr");

    let paths =
        SoldrPaths::from_env_root_and_home(Some(cache_dir.clone()), Ok(home_root.clone())).unwrap();
    assert_eq!(paths.root, cache_dir);

    // `<HOME>/cache` (a sibling of `<HOME>/.soldr`, not inside `.soldr`) must also succeed.
    let home_sibling_cache = temp.path().join("home").join("cache");
    let sibling_paths =
        SoldrPaths::from_env_root_and_home(Some(home_sibling_cache.clone()), Ok(home_root))
            .unwrap();
    assert_eq!(sibling_paths.root, home_sibling_cache);
}

#[test]
fn prune_config_defaults_and_custom_values_parse() {
    let empty: SoldrConfig = toml::from_str("").unwrap();
    assert_eq!(empty.prune, PruneConfig::default());
    assert!(empty.prune.enabled);
    assert_eq!(empty.prune.idle_secs, 3600);

    let section_only: SoldrConfig = toml::from_str("[prune]\n").unwrap();
    assert_eq!(section_only.prune, PruneConfig::default());

    let custom: SoldrConfig =
        toml::from_str("[prune]\nenabled = false\nidle_secs = 1800\n").unwrap();
    assert!(!custom.prune.enabled);
    assert_eq!(custom.prune.idle_secs, 1800);
}

/// soldr#4850: two different `SOLDR_CACHE_DIR` roots resolve one managed
/// rustup home, so the second installs nothing. Before, each root had its
/// own `<root>/rustup` and downloaded every toolchain again.
#[test]
fn private_roots_share_one_managed_rustup_home() {
    let home = PathBuf::from("/home/user/.soldr");
    let resolve = |root: &str| {
        SoldrPaths::from_env_root_and_home_with_store(
            Some(PathBuf::from(root)),
            Ok(home.clone()),
            None,
        )
        .unwrap()
    };
    let (a, b) = (resolve("/scratch/root-a"), resolve("/scratch/root-b"));
    assert_ne!(a.root, b.root);
    assert_eq!(a.managed_rustup_home(), home.join("rustup"));
    assert_eq!(a.managed_rustup_home(), b.managed_rustup_home());
    assert_eq!(a.rustup_home_anchor(), RustupHomeAnchor::Shared);
    // The cargo home still follows the root.
    assert_eq!(
        a.managed_cargo_home(),
        PathBuf::from("/scratch/root-a/cargo")
    );

    // `SOLDR_RUSTUP_HOME` wins; an empty value means unset.
    let explicit =
        resolve("/scratch/root-a").with_rustup_home_env(Some(OsStr::new("/fleet/rustup")), None);
    assert_eq!(
        explicit.managed_rustup_home(),
        PathBuf::from("/fleet/rustup")
    );
    assert_eq!(explicit.rustup_home_anchor(), RustupHomeAnchor::Override);
    let empty = resolve("/scratch/root-a").with_rustup_home_env(Some(OsStr::new("")), None);
    assert_eq!(empty.rustup_home_anchor(), RustupHomeAnchor::Shared);

    // A lower-backed run keeps a private home: its toolchain links are per root.
    let lower = resolve("/scratch/root-a").with_rustup_home_env(None, Some(OsStr::new("/lower")));
    assert_eq!(
        lower.managed_rustup_home(),
        PathBuf::from("/scratch/root-a/rustup")
    );
    assert_eq!(lower.rustup_home_anchor(), RustupHomeAnchor::Root);
}

/// soldr#4850: isolated instances never resolve the shared home, with or
/// without the override. Tests and scopes must not touch `~/.soldr/rustup`.
#[test]
fn synthetic_and_scoped_roots_keep_a_private_rustup_home() {
    let synthetic = SoldrPaths::with_root(PathBuf::from("/tmp/synthetic"));
    assert_eq!(
        synthetic.managed_rustup_home(),
        PathBuf::from("/tmp/synthetic/rustup")
    );
    assert_eq!(synthetic.rustup_home_anchor(), RustupHomeAnchor::Root);

    let scope = crate::core::scope::ScopeId::sanitize("job-1").unwrap();
    let base = SoldrPaths::from_env_root_and_home_with_store(
        Some(PathBuf::from("/scratch/root-a")),
        Ok(PathBuf::from("/home/user/.soldr")),
        None,
    )
    .unwrap();
    let scoped = base
        .scoped(&scope)
        .with_rustup_home_env(Some(OsStr::new("/fleet/rustup")), None);
    assert_eq!(scoped.managed_rustup_home(), scoped.root.join("rustup"));
    assert_eq!(scoped.rustup_home_anchor(), RustupHomeAnchor::Root);

    // No home directory: fall back to the root.
    let homeless = SoldrPaths::from_env_root_and_home_with_store(
        Some(PathBuf::from("/scratch/root-a")),
        Err(SoldrError::NoHomeDir),
        None,
    )
    .unwrap();
    assert_eq!(homeless.rustup_home_anchor(), RustupHomeAnchor::Root);
}
