//! Two repositories on one host share registry artifacts (forge-ci/soldr#4402).
//!
//! rustc embeds a registry crate's absolute source path, which lives under
//! `$CARGO_HOME/registry/src/`, so zccache keys on it. Before #4402,
//! `soldr cargo` gave a repository with a project `.cargo/config.toml` the
//! host home `~/.cargo`, and a repository without one soldr's managed
//! `~/.soldr/cargo`. The same crate then unpacked at two paths, and the
//! second repository missed every registry crate (lokr: 0/278).
//!
//! The fixture reproduces that shape exactly:
//! - a local registry serving `dep 1.0.0`, which cargo unpacks into
//!   `$CARGO_HOME/registry/src`;
//! - repo A, which has a config-only `.cargo/`;
//! - repo B, which has none;
//! - no `CARGO_HOME` set, with both the host home and soldr's managed home
//!   present.
//!
//! A builds first into its own fresh target dir, then B into another. `dep`
//! must be a HIT in B.

use crate::agent_worktree_share::FixtureGuard;
use crate::common;
use crate::common::unique_temp_dir;
use crate::out_dir_cross_worktree::{caller_rustup_home, crate_outcome, Outcome};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[test]
fn two_repos_share_registry_artifacts() {
    // The fixture uses `tar` and `sha256sum`, and the canonical Linux lane owns it.
    if !matches!(
        soldr_platform::host::facts::os(),
        soldr_platform::host::facts::HostOs::Linux
    ) {
        return;
    }
    let workdir = unique_temp_dir("shared-cargo-home");
    let cache_dir = workdir.join("shared-cache");
    let home = workdir.join("home");
    // Both candidate homes exist, as on a real fleet host.
    fs::create_dir_all(home.join(".cargo").join("bin")).expect("host cargo home");
    fs::create_dir_all(cache_dir.join("cargo")).expect("managed cargo home");
    // soldr classifies a toolchain as managed by where it lives. Alias the
    // caller's rustup home as this fixture's managed one, so both repos run
    // a *managed* cargo with no network or second toolchain install. That is
    // the fleet's case: lokr and zccache both ran ~/.soldr/rustup's cargo.
    let rustup = caller_rustup_home();
    soldr_platform::fs::links::create(
        rustup.to_str().expect("UTF-8 rustup home"),
        &cache_dir.join("rustup"),
        true,
    )
    .expect("alias managed rustup home");
    let _broker = common::BrokerHomeGuard::new(&cache_dir, &home);
    let guard = FixtureGuard::new(workdir.clone(), cache_dir.clone()).with_home(home.clone());

    let registry = workdir.join("registry");
    write_local_registry(&registry);
    // The repos live under the fixture's HOME, as real checkouts do, so no
    // ancestor `.cargo/` outside the fixture (the developer's own) is seen.
    let repo_a = write_repo(&home.join("a").join("repo-a"), "repo_a", true);
    let repo_b = write_repo(&home.join("b").join("repo-b"), "repo_b", false);

    let first = soldr_cargo_check(&repo_a, &registry, &cache_dir, &home);
    assert_eq!(crate_outcome(&first, "dep"), Some(Outcome::Miss), "{first}");
    let second = soldr_cargo_check(&repo_b, &registry, &cache_dir, &home);
    assert_eq!(
        crate_outcome(&second, "dep"),
        Some(Outcome::Hit),
        "repo B must reuse repo A's registry artifact: one CARGO_HOME per host: {second}"
    );
    let unpacked = |cargo_home: &Path| {
        fs::read_dir(cargo_home.join("registry").join("src"))
            .map(|entries| entries.count())
            .unwrap_or(0)
    };
    assert_eq!(
        unpacked(&cache_dir.join("cargo")),
        0,
        "no build may unpack into soldr's managed cargo home"
    );
    assert_eq!(
        unpacked(&home.join(".cargo")),
        1,
        "one host registry source"
    );
    guard.stop_and_assert_exited();
}

fn write_local_registry(registry: &Path) {
    let staging = registry.join("staging").join("dep-1.0.0");
    fs::create_dir_all(staging.join("src")).expect("dep src");
    fs::write(
        staging.join("Cargo.toml"),
        "[package]\nname = \"dep\"\nversion = \"1.0.0\"\nedition = \"2021\"\n",
    )
    .expect("dep manifest");
    fs::write(
        staging.join("src").join("lib.rs"),
        "pub fn value() -> u32 {\n    41 + 1\n}\n",
    )
    .expect("dep lib.rs");
    let crate_file = registry.join("dep-1.0.0.crate");
    run(Command::new("tar")
        .arg("-czf")
        .arg(&crate_file)
        .arg("-C")
        .arg(registry.join("staging"))
        .arg("dep-1.0.0"));
    let cksum = sha256_hex(&crate_file);
    let index = registry.join("index").join("3").join("d");
    fs::create_dir_all(&index).expect("index dir");
    fs::write(
        index.join("dep"),
        format!(
            "{{\"name\":\"dep\",\"vers\":\"1.0.0\",\"deps\":[],\"cksum\":\"{cksum}\",\"features\":{{}},\"yanked\":false}}\n"
        ),
    )
    .expect("index entry");
}

fn sha256_hex(path: &Path) -> String {
    let output = Command::new("sha256sum")
        .arg(path)
        .output()
        .expect("spawn sha256sum");
    assert!(output.status.success(), "sha256sum failed");
    String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .next()
        .expect("sha256sum digest")
        .to_string()
}

fn run(command: &mut Command) {
    let status = command.status().expect("spawn fixture command");
    assert!(status.success(), "fixture command failed: {command:?}");
}

fn write_repo(dir: &Path, name: &str, project_config: bool) -> PathBuf {
    fs::create_dir_all(dir.join("src")).expect("repo src");
    fs::write(
        dir.join("Cargo.toml"),
        format!(
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ndep = \"1.0.0\"\n\n[workspace]\n"
        ),
    )
    .expect("repo manifest");
    fs::write(
        dir.join("src").join("main.rs"),
        "fn main() {\n    println!(\"{}\", dep::value());\n}\n",
    )
    .expect("repo main.rs");
    if project_config {
        // Project configuration only: no `bin/`, so it is not a cargo home.
        fs::create_dir_all(dir.join(".cargo")).expect("repo .cargo");
        fs::write(
            dir.join(".cargo").join("config.toml"),
            "[term]\nverbose = false\n",
        )
        .expect("repo cargo config");
    }
    dir.to_path_buf()
}

fn soldr_cargo_check(repo: &Path, registry: &Path, cache_dir: &Path, home: &Path) -> String {
    let registry = common::toml_string(registry);
    let mut command = common::isolated_soldr_command();
    command
        .args(["cargo", "check", "--offline"])
        .arg("--config")
        .arg("source.crates-io.replace-with=\"fixture\"")
        .arg("--config")
        .arg(format!("source.fixture.local-registry=\"{registry}\""))
        .arg("--target-dir")
        .arg(repo.join("target"))
        .current_dir(repo)
        .env("SOLDR_CACHE_DIR", cache_dir)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("RUSTUP_HOME", caller_rustup_home())
        .env_remove("CARGO_HOME")
        .env("SOLDR_ALLOW_UNPINNED", "1")
        .env_remove("CARGO_TARGET_DIR");
    let output = command.output().expect("spawn soldr cargo check");
    let rendered = format!(
        "stdout={}; stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert!(
        output.status.success(),
        "soldr cargo check failed in {}: {rendered}",
        repo.display()
    );
    rendered
}
