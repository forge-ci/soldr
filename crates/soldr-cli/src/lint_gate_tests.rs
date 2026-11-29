use super::*;

#[test]
fn default_pin_matches_soldrs_own_ci_toml() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let (pin, source) = resolve_pin(&root).unwrap();
    assert!(matches!(source, PinSource::CiToml(_)));
    assert_eq!(
        pin, DEFAULT_CI_YML_PIN,
        "bump DEFAULT_CI_YML_PIN with ci.toml"
    );
}

#[test]
fn malformed_pin_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("ci.toml"), "linter = \"nope\"\n").unwrap();
    assert!(resolve_pin(dir.path()).is_err());
}

#[test]
fn argv_passes_arguments_through() {
    let argv = gate_argv("o/r@abc", &["--lane".into(), "rust".into()]);
    assert_eq!(
        argv.join(" "),
        "uvx --with pyyaml --from git+https://github.com/o/r@abc ci-lint local-gate run --lane rust"
    );
}
