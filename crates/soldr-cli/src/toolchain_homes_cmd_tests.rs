use super::*;
use std::ffi::OsString;

fn fixture() -> (kernal_api::fs::TemporaryDirectory, SoldrPaths, PathBuf) {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(temp.path().join("soldr"));
    let user = temp.path().join("user");
    (temp, paths, user)
}

/// soldr#4844: the `schema_version: 1` field set is a contract.
#[test]
fn json_fields_are_pinned() {
    let (_temp, paths, user) = fixture();
    let output = homes_output(
        &ToolchainEnv::default(),
        &paths,
        None,
        Some(&user),
        None,
        "host",
    );
    let value = serde_json::to_value(&output).unwrap();
    let mut keys: Vec<&str> = value
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "cargo_home",
            "channel",
            "command",
            "dist_server",
            "errors",
            "lower",
            "managed_rustup_home",
            "rustup_install",
            "rustup_search",
            "schema_version",
            "serving_rustup_home",
            "toolchain_store",
            "warnings",
        ]
    );
    assert_eq!(value["managed_rustup_home"], "root");
    assert_eq!(value["schema_version"], 1);
    assert_eq!(value["command"], "homes");
    let home = value["rustup_install"].as_object().unwrap();
    let mut home_keys: Vec<&str> = home.keys().map(String::as_str).collect();
    home_keys.sort_unstable();
    assert_eq!(home_keys, ["exists", "origin", "path"]);
}

#[test]
fn unset_explicit_and_lower_backed_configurations() {
    let (temp, paths, user) = fixture();

    let unset = homes_output(
        &ToolchainEnv::default(),
        &paths,
        None,
        Some(&user),
        None,
        "host",
    );
    let value = serde_json::to_value(&unset).unwrap();
    assert_eq!(value["rustup_search"][0]["origin"], "managed");
    assert_eq!(value["rustup_search"][1]["origin"], "user_default");
    assert_eq!(value["rustup_install"]["origin"], "managed");
    assert_eq!(value["cargo_home"]["origin"], "managed");
    assert_eq!(value["lower"], serde_json::Value::Null);
    assert!(unset.warnings.is_empty() && unset.errors.is_empty());

    let explicit_home = temp.path().join("caller-rustup");
    let explicit = ToolchainEnv {
        rustup_home: Some(explicit_home.clone().into_os_string()),
        cargo_home: Some(OsString::from("/caller/cargo")),
        lower: Some(OsString::from("/lower")),
        dist_server: Some(OsString::from("https://mirror.example")),
        ..ToolchainEnv::default()
    };
    let output = homes_output(&explicit, &paths, None, Some(&user), None, "host");
    let value = serde_json::to_value(&output).unwrap();
    assert_eq!(value["rustup_search"].as_array().unwrap().len(), 1);
    assert_eq!(value["rustup_install"]["origin"], "env");
    assert_eq!(value["cargo_home"]["origin"], "env");
    assert_eq!(value["lower"], "/lower");
    assert_eq!(value["dist_server"], "https://mirror.example");
    // An explicit home together with a lower is a warning, shown in both forms.
    assert_eq!(output.warnings.len(), 1);
    assert!(human_lines(&output)
        .iter()
        .any(|line| line.starts_with("warning: ")));
}

#[test]
fn a_home_that_is_a_file_is_an_error() {
    let (temp, paths, user) = fixture();
    let file = temp.path().join("a-file");
    std::fs::write(&file, b"x").unwrap();
    let env = ToolchainEnv {
        rustup_home: Some(file.into_os_string()),
        ..ToolchainEnv::default()
    };
    let output = homes_output(&env, &paths, None, Some(&user), None, "host");
    assert_eq!(output.errors.len(), 1);
    assert!(human_lines(&output)
        .iter()
        .any(|line| line.starts_with("error: ")));
}
