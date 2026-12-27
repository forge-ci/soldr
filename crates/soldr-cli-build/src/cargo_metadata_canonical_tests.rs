use super::*;

fn parse(body: &str) -> Result<CanonicalProfile, SoldrError> {
    CanonicalProfile::parse(toml::from_str(body).unwrap())
}

#[test]
fn reads_canonical_profile_and_unify_defaults_to_auto() {
    let profile = parse("").unwrap();
    assert_eq!(profile.enforce, CanonicalEnforce::Warn);
    assert_eq!(profile.features, CanonicalFeatures::Explicit(vec![]));
    assert!(profile.default_features && profile.dev_targets);
    assert_eq!(profile.packages, CanonicalPackages::Workspace);
    assert_eq!(profile.target, CanonicalTarget::ExplicitHost);
    assert_eq!(profile.clippy_args, ["-D", "warnings"]);
    assert_eq!(profile.unify, CanonicalUnify::Auto);
    let profile = parse(
        r#"features = ["b", "a", "a"]
unify = "workspace"
[alternates.e2e]
features = ["e2e"]
packages = ["a"]
dev-targets = false
clippy-args = []"#,
    )
    .unwrap();
    assert_eq!(
        profile.features,
        CanonicalFeatures::Explicit(vec!["a".into(), "b".into()])
    );
    assert_eq!(profile.unify, CanonicalUnify::Workspace);
    assert_eq!(profile.alternates[0].name, "e2e");
    assert_eq!(profile.alternates[0].dev_targets, Some(false));
}

#[test]
fn canonical_profile_present_absent_fallback_and_workspace_precedence() {
    for (body, expected) in [
        ("[package]\nname = 'a'", None),
        ("[workspace]\nmembers = []", None),
        ("[package.metadata.soldr.cargo]\nenforce = 'refuse'", Some(CanonicalEnforce::Refuse)),
        ("[package.metadata.soldr.cargo]\nenforce = 'refuse'\n[workspace.metadata.soldr.cargo]\nenforce = 'off'", Some(CanonicalEnforce::Off)),
        ("[workspace.metadata.soldr]\ntargets = []\n[package.metadata.soldr.cargo]\nenforce = 'refuse'", None),
    ] {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), body).unwrap();
        assert_eq!(profile_from(dir.path()).unwrap().map(|(p, _)| p.enforce), expected, "{body}");
    }
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    assert!(profile_from(dir.path()).unwrap().is_none());
}

#[test]
fn canonical_profile_finds_workspace_from_member_and_explicit_pointer() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root = dir.path().join("workspace");
    let member = root.join("a");
    std::fs::create_dir_all(&member).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[workspace.metadata.soldr.cargo]\nfeatures = 'all'",
    )
    .unwrap();
    std::fs::write(member.join("Cargo.toml"), "[package]\nname = 'a'").unwrap();
    assert_eq!(
        profile_from(&member).unwrap().unwrap().1,
        root.join("Cargo.toml")
    );
    let detached = dir.path().join("detached");
    std::fs::create_dir_all(&detached).unwrap();
    std::fs::write(
        detached.join("Cargo.toml"),
        "[package]\nworkspace = '../workspace'",
    )
    .unwrap();
    assert_eq!(
        profile_from(&detached).unwrap().unwrap().0.features,
        CanonicalFeatures::All
    );
}

#[test]
fn canonical_profile_rejects_invalid_combinations_and_unknown_keys() {
    for (body, fragment) in [
        (
            "features = 'all'\ndefault-features = false",
            "default-features",
        ),
        ("packages = ['a']\nexclude = ['b']", "exclude"),
        ("packages = ['a']\nexclude = []", "exclude"),
        ("typo = true", "typo"),
        ("[alternates.e2e]\ntypo = true", "typo"),
        (
            "default-features = false\n[alternates.e2e]\nfeatures = 'all'",
            "default-features",
        ),
        (
            "features = 'all'\n[alternates.headless]\ndefault-features = false",
            "default-features",
        ),
        (
            "[alternates.bad]\nfeatures = 'all'\ndefault-features = false",
            "default-features",
        ),
        (
            "[alternates.bad]\npackages = ['a']\nexclude = ['b']",
            "exclude",
        ),
        (
            "packages = ['a']\n[alternates.bad]\nexclude = ['b']",
            "exclude",
        ),
    ] {
        let err = parse(body).unwrap_err();
        assert!(
            matches!(err, SoldrError::InvalidConfiguration { .. }),
            "expected InvalidConfiguration for {body:?}, got {err:?}"
        );
        assert!(err.to_string().contains(fragment), "{body}");
    }
}

#[test]
fn canonical_profile_enum_errors_name_the_key_and_allowed_values() {
    for (key, allowed) in [
        ("enforce", vec!["off", "warn", "refuse"]),
        ("features", vec!["all", "list"]),
        ("packages", vec!["workspace", "list"]),
        ("target", vec!["explicit-host", "implicit"]),
        ("unify", vec!["auto", "workspace", "off"]),
    ] {
        let err = parse(&format!("{key} = 'typo'")).unwrap_err();
        assert!(
            matches!(err, SoldrError::InvalidConfiguration { .. }),
            "expected InvalidConfiguration for {key}, got {err:?}"
        );
        let error = err.to_string();
        assert!(error.contains(key), "{error}");
        for value in allowed {
            assert!(error.contains(value), "{error}");
        }
    }
}

#[test]
fn canonical_profile_reports_malformed_and_missing_manifest_with_typed_errors() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let manifest = dir.path().join("Cargo.toml");
    std::fs::write(&manifest, "[broken").unwrap();
    let parse_err = profile_from(dir.path()).unwrap_err();
    assert!(
        matches!(
            &parse_err,
            SoldrError::ManifestParse {
                kind: "Cargo.toml",
                path,
                ..
            } if path == &manifest
        ),
        "expected ManifestParse for malformed manifest, got {parse_err:?}"
    );
    assert!(parse_err.to_string().contains("Cargo.toml"));

    let missing_workspace = dir.path().join("member");
    std::fs::create_dir_all(&missing_workspace).unwrap();
    std::fs::write(
        missing_workspace.join("Cargo.toml"),
        "[package]\nname = 'member'\nworkspace = '../nonexistent'\n",
    )
    .unwrap();
    let read_err = profile_from(&missing_workspace).unwrap_err();
    assert!(
        matches!(
            &read_err,
            SoldrError::ManifestRead {
                kind: "Cargo.toml",
                path,
                ..
            } if path.ends_with(Path::new("nonexistent").join("Cargo.toml"))
        ),
        "expected ManifestRead for missing pointed workspace manifest, got {read_err:?}"
    );
}

#[test]
fn canonical_profile_accepts_headless_alternates_with_default_features_and_exclude() {
    let profile = parse(
        r#"default-features = true
packages = "workspace"
dev-targets = true

[alternates.headless]
default-features = false
exclude = ["soldr-ui", "alpha", "soldr-ui"]

[alternates.headless-cli-binary]
packages = ["soldr-cli"]
default-features = false
dev-targets = false
"#,
    )
    .expect("soldr#5574: alternates must accept default-features and exclude");
    assert_eq!(profile.alternates.len(), 2);
    assert_eq!(profile.alternates[0].name, "headless");
    assert_eq!(profile.alternates[0].default_features, Some(false));
    assert_eq!(
        profile.alternates[0].exclude,
        Some(vec!["alpha".into(), "soldr-ui".into()])
    );
    assert_eq!(profile.alternates[0].packages, None);
    assert_eq!(profile.alternates[0].dev_targets, None);

    assert_eq!(profile.alternates[1].name, "headless-cli-binary");
    assert_eq!(
        profile.alternates[1].packages,
        Some(CanonicalPackages::Explicit(vec!["soldr-cli".into()]))
    );
    assert_eq!(profile.alternates[1].default_features, Some(false));
    assert_eq!(profile.alternates[1].dev_targets, Some(false));
    assert_eq!(profile.alternates[1].exclude, None);

    // An alternate may re-enable default-features when enabling features = "all",
    // or widen packages = "workspace" while setting exclude.
    let overrides = parse(
        r#"default-features = false
packages = ["a"]

[alternates.all-features]
default-features = true
features = "all"

[alternates.ws-filtered]
packages = "workspace"
exclude = ["b"]
"#,
    )
    .expect("valid alternate overrides must parse");
    assert_eq!(overrides.alternates[0].default_features, Some(true));
    assert_eq!(
        overrides.alternates[0].features,
        Some(CanonicalFeatures::All)
    );
    assert_eq!(
        overrides.alternates[1].packages,
        Some(CanonicalPackages::Workspace)
    );
    assert_eq!(overrides.alternates[1].exclude, Some(vec!["b".into()]));
}

#[test]
fn canonical_profile_merges_bootstrap_compatible_cargo_alternates_table() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    std::fs::write(
        dir.path().join("Cargo.toml"),
        r#"[workspace]
members = []

[workspace.metadata.soldr.cargo]
packages = "workspace"
default-features = true
dev-targets = true

[workspace.metadata.soldr.cargo.alternates.cli-binary]
packages = ["soldr-cli"]
dev-targets = false

[workspace.metadata.soldr.cargo-alternates.headless]
default-features = false
exclude = ["soldr-ui"]
"#,
    )
    .unwrap();
    let (profile, _) = profile_from(dir.path()).unwrap().unwrap();
    assert_eq!(profile.alternates.len(), 2);
    assert_eq!(profile.alternates[0].name, "cli-binary");
    assert_eq!(profile.alternates[1].name, "headless");
    assert_eq!(profile.alternates[1].default_features, Some(false));
    assert_eq!(profile.alternates[1].exclude, Some(vec!["soldr-ui".into()]));

    // Duplicate alternate name across both tables is rejected loudly.
    std::fs::write(
        dir.path().join("Cargo.toml"),
        r#"[workspace]
members = []
[workspace.metadata.soldr.cargo.alternates.headless]
dev-targets = false
[workspace.metadata.soldr.cargo-alternates.headless]
default-features = false
"#,
    )
    .unwrap();
    assert!(profile_from(dir.path())
        .unwrap_err()
        .to_string()
        .contains("duplicate alternate"));
}
