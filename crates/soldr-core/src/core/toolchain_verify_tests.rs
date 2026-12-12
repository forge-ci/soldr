use super::*;
use std::path::PathBuf;

const HOST: &str = "x86_64-unknown-linux-gnu";

fn write(path: &Path) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, b"x").unwrap();
}

/// A complete rustup-shaped install: rustc, cargo and rust-std components.
fn complete(root: &Path) -> PathBuf {
    let dir = root.join(format!("1.98.1-{HOST}"));
    let rustlib = dir.join(RUSTLIB);
    let components = [
        (format!("rustc-{HOST}"), vec![exe("rustc")]),
        (format!("cargo-{HOST}"), vec![exe("cargo")]),
        (
            format!("rust-std-{HOST}"),
            vec![format!("lib/rustlib/{HOST}/lib/libcore-0.rlib")],
        ),
    ];
    std::fs::create_dir_all(&rustlib).unwrap();
    let mut listed = String::new();
    for (name, files) in &components {
        listed.push_str(name);
        listed.push('\n');
        let mut manifest = String::new();
        for file in files {
            write(&dir.join(file));
            manifest.push_str(&format!("file:{file}\n"));
        }
        std::fs::write(rustlib.join(format!("manifest-{name}")), manifest).unwrap();
    }
    std::fs::write(rustlib.join("components"), listed).unwrap();
    write(&dir.join(CHANNEL_MANIFEST));
    write(&dir.join(INSTALL_CONFIG));
    dir
}

#[test]
fn a_complete_install_has_no_defects_at_either_depth() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let dir = complete(temp.path());
    assert_eq!(verify_toolchain_dir(&dir, VerifyDepth::Shallow), vec![]);
    assert_eq!(verify_toolchain_dir(&dir, VerifyDepth::Deep), vec![]);
    assert_eq!(
        verify_toolchain_dir(&temp.path().join("absent"), VerifyDepth::Deep),
        vec![]
    );
}

/// soldr#4840 (a): `components` lists a component that has no manifest.
#[test]
fn a_listed_component_without_a_manifest_is_a_defect() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let dir = complete(temp.path());
    let component = format!("rust-std-{HOST}");
    std::fs::remove_file(dir.join(RUSTLIB).join(format!("manifest-{component}"))).unwrap();
    assert_eq!(
        verify_toolchain_dir(&dir, VerifyDepth::Shallow),
        vec![ToolchainDefect::MissingManifest { component }]
    );
}

/// soldr#4840 (b): the cargo component is listed but `bin/cargo` is gone.
#[test]
fn a_missing_cargo_binary_is_a_defect() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let dir = complete(temp.path());
    std::fs::remove_file(dir.join(exe("cargo"))).unwrap();
    assert_eq!(
        verify_toolchain_dir(&dir, VerifyDepth::Shallow),
        vec![ToolchainDefect::MissingBinary { path: exe("cargo") }]
    );
}

/// soldr#4840 (c): no `multirust-config.toml`.
#[test]
fn a_missing_install_config_is_a_defect() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let dir = complete(temp.path());
    std::fs::remove_file(dir.join(INSTALL_CONFIG)).unwrap();
    assert_eq!(
        verify_toolchain_dir(&dir, VerifyDepth::Shallow),
        vec![ToolchainDefect::MissingConfig {
            path: INSTALL_CONFIG.to_owned()
        }]
    );
}

/// soldr#4840 (d): a manifest lists a file that is absent. Only the deep
/// check reads manifest entries.
#[test]
fn a_missing_manifest_entry_is_a_deep_defect_only() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let dir = complete(temp.path());
    let path = format!("lib/rustlib/{HOST}/lib/libcore-0.rlib");
    std::fs::remove_file(dir.join(&path)).unwrap();
    assert_eq!(verify_toolchain_dir(&dir, VerifyDepth::Shallow), vec![]);
    assert_eq!(
        verify_toolchain_dir(&dir, VerifyDepth::Deep),
        vec![ToolchainDefect::MissingPayload {
            component: format!("rust-std-{HOST}"),
            path
        }]
    );
    assert_eq!(component_payload_complete(&dir, "rust-std"), Some(false));
    assert_eq!(component_payload_complete(&dir, "cargo"), Some(true));
    assert_eq!(component_payload_complete(&dir, "rustc-dev"), None);
}

/// A directory with no `components` file is not rustup-managed: only the
/// compiler and channel manifest are required.
#[test]
fn an_unmanaged_directory_is_judged_on_compiler_and_channel_manifest_only() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let dir = temp.path().join("custom");
    write(&dir.join(exe("rustc")));
    assert_eq!(
        verify_toolchain_dir(&dir, VerifyDepth::Deep),
        vec![ToolchainDefect::MissingConfig {
            path: CHANNEL_MANIFEST.to_owned()
        }]
    );
    write(&dir.join(CHANNEL_MANIFEST));
    assert_eq!(verify_toolchain_dir(&dir, VerifyDepth::Deep), vec![]);
}

/// A tree with a `components` list and none of rustup's other records is not
/// a rustup install; it is not judged on them.
#[test]
fn a_components_list_alone_does_not_make_a_tree_rustup_managed() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let dir = temp.path().join("synthetic");
    write(&dir.join(exe("rustc")));
    write(&dir.join(CHANNEL_MANIFEST));
    std::fs::write(
        dir.join(RUSTLIB).join("components"),
        "rustc-dev-x\ncargo-x\n",
    )
    .unwrap();
    assert_eq!(verify_toolchain_dir(&dir, VerifyDepth::Deep), vec![]);
}
