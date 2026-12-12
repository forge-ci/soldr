use super::*;

fn write(path: &Path, body: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, body).unwrap();
}

fn declaring_workspace(root: &Path, allow: &str) {
    write(
        &root.join("Cargo.toml"),
        &format!(
            "[workspace]\nmembers = [\"crates/app\"]\nexclude = [\"lints\"]\n\n\
             [workspace.metadata.soldr]\nallow_features = {allow}\n"
        ),
    );
    write(
        &root.join("crates/app/Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
    );
    write(
        &root.join("lints/Cargo.toml"),
        "[package]\nname = \"lints\"\nversion = \"0.1.0\"\n\n[workspace]\n",
    );
}

#[test]
fn a_primary_member_of_a_declaring_workspace_forbids_every_feature() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    declaring_workspace(dir.path(), "[]");
    assert_eq!(
        flag_for_unit(true, Some(&dir.path().join("crates/app"))),
        Some("-Zallow-features=".to_string())
    );
}

#[test]
fn declared_features_are_listed_comma_separated() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    declaring_workspace(dir.path(), "[\"box_patterns\", \"let_chains\"]");
    assert_eq!(
        flag_for_unit(true, Some(&dir.path().join("crates/app"))),
        Some("-Zallow-features=box_patterns,let_chains".to_string())
    );
}

#[test]
fn dependencies_and_nested_workspaces_are_never_touched() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    declaring_workspace(dir.path(), "[]");
    // Not selected by Cargo: a registry or path dependency.
    assert_eq!(
        flag_for_unit(false, Some(&dir.path().join("crates/app"))),
        None
    );
    // A Dylint library is its own workspace and needs `rustc_private`.
    assert_eq!(flag_for_unit(true, Some(&dir.path().join("lints"))), None);
    assert_eq!(flag_for_unit(true, None), None);
}

#[test]
fn an_undeclared_workspace_gets_no_flag() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    write(
        &dir.path().join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/app\"]\n",
    );
    write(
        &dir.path().join("crates/app/Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
    );
    assert_eq!(
        flag_for_unit(true, Some(&dir.path().join("crates/app"))),
        None
    );
}

#[test]
fn injection_follows_the_compiler_and_keeps_an_explicit_flag() {
    let args: Vec<String> = ["soldr", "rustc", "--crate-name", "app"]
        .map(String::from)
        .to_vec();
    assert_eq!(
        inject(&args, Some("-Zallow-features=".into())),
        ["soldr", "rustc", "-Zallow-features=", "--crate-name", "app"].map(String::from)
    );
    let explicit: Vec<String> = [
        "soldr",
        "rustc",
        "-Z",
        "allow-features=x",
        "--crate-name",
        "a",
    ]
    .map(String::from)
    .to_vec();
    assert_eq!(
        inject(&explicit, Some("-Zallow-features=".into())),
        explicit
    );
    assert_eq!(inject(&args, None), args);
}
