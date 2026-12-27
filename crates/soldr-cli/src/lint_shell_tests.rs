use super::*;
use crate::cargo_metadata_soldr::ShellLintConfig;

fn write(root: &Path, name: &str, body: &str) {
    let path = root.join(name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, body).unwrap();
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn finds_sh_files_and_shebang_scripts_but_not_vendored_or_python() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root = dir.path();
    write(root, "a.sh", "echo a\n");
    write(root, "bin/tool", "#!/usr/bin/env bash\necho b\n");
    write(root, "lint", "#!/bin/sh\necho c\n");
    write(root, "py_script", "#!/usr/bin/env python3\nprint(1)\n");
    write(root, "plain", "no shebang\n");
    write(root, "x.py", "#!/bin/bash\n");
    write(root, "vendor/v.sh", "echo v\n");
    write(root, "node_modules/n/n.sh", "echo n\n");
    assert_eq!(
        shell_files(root).await,
        vec![
            PathBuf::from("a.sh"),
            PathBuf::from("bin/tool"),
            PathBuf::from("lint")
        ]
    );
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn no_shell_files_means_no_steps() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    write(dir.path(), "README.md", "hi\n");
    assert!(plan(dir.path(), &LintConfig::default())
        .await
        .unwrap()
        .is_empty());
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn opt_out_skips_discovery() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    write(dir.path(), "a.sh", "echo a\n");
    let config = LintConfig {
        shell: ShellLintSetting::Enabled(false),
        ..LintConfig::default()
    };
    assert!(plan(dir.path(), &config).await.unwrap().is_empty());
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn inexact_version_is_rejected() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    write(dir.path(), "a.sh", "echo a\n");
    let config = LintConfig {
        shell: ShellLintSetting::Overrides(ShellLintConfig {
            version: "latest".into(),
            ..Default::default()
        }),
        ..LintConfig::default()
    };
    assert!(plan(dir.path(), &config).await.is_err());
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn default_plan_pins_shellcheck_at_info_severity() {
    if resolve_tool("uv", Path::new(".")).is_none() {
        return;
    }
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    write(dir.path(), "a.sh", "echo a\n");
    let steps = plan(dir.path(), &LintConfig::default()).await.unwrap();
    let PlannedStep::Python(step) = &steps[0] else {
        panic!("expected a pinned tool step");
    };
    assert_eq!(step.label, "shell: shellcheck");
    let args = step.args.join(" ");
    assert!(args.contains("shellcheck-py==0.11.0.1 shellcheck -S info a.sh"));
}
