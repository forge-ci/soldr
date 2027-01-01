//! Credential-free builds use the real Cargo front door and local daemon.
//! Each case keeps Forge registration, Git state, and build outputs private.

use crate::common;
use soldr_cli::core::{CommandEnvExt as _, EnvKey};
use std::fs;
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Instant;

struct Project {
    root: PathBuf,
    home: PathBuf,
    worktree: PathBuf,
    _broker_guard: common::BrokerHomeGuard,
}

impl Project {
    fn new(label: &str) -> Self {
        let root = common::unique_temp_dir(label);
        let home = root.join("home");
        let worktree = root.join("worktree");
        let cache = root.join("cache");
        fs::create_dir_all(&home).expect("create private home");
        fs::create_dir_all(worktree.join("src")).expect("create project");
        fs::write(
            worktree.join("Cargo.toml"),
            "[package]\nname = \"contributor\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[profile.dev]\ndebug = false\n",
        )
        .expect("write manifest");
        let pin = soldr_cli::fetch::known_tools::DYLINT_DRIVER_NIGHTLY;
        fs::write(
            worktree.join("rust-toolchain.toml"),
            format!("[toolchain]\nchannel=\"{pin}\"\n"),
        )
        .expect("write nightly");
        fs::write(worktree.join("src/lib.rs"), "pub fn local() {}\n").expect("write source");
        // An empty repository written by hand: the macOS Recovery replay
        // guest has no git binary.
        for dir in ["objects", "refs/heads"] {
            fs::create_dir_all(worktree.join(".git").join(dir)).expect("create Git directory");
        }
        fs::write(worktree.join(".git/HEAD"), "ref: refs/heads/main\n").expect("write HEAD");
        fs::write(
            worktree.join(".git/config"),
            "[core]\n\trepositoryformatversion = 0\n\tbare = false\n",
        )
        .expect("write Git config");
        let _broker_guard = common::BrokerHomeGuard::new(&cache, &home);
        Self {
            root,
            home,
            worktree,
            _broker_guard,
        }
    }

    fn command(&self) -> Command {
        let mut command = common::isolated_soldr_command_in(&self.worktree);
        command
            .env_key(EnvKey::Home, &self.home)
            .env_key(EnvKey::Userprofile, &self.home)
            .env_key(EnvKey::Localappdata, self.home.join("AppData/Local"))
            .env_key(EnvKey::CargoHome, self.home.join(".cargo"))
            .env_key(EnvKey::SoldrCacheDir, self.root.join("cache"));

        let rustup_home = EnvKey::RustupHome
            .get_os()
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                soldr_cli::core::user_home_dir()
                    .expect("toolchain home")
                    .join(".rustup")
            });
        command.env_key(EnvKey::RustupHome, rustup_home);
        for key in [
            EnvKey::CargoBuildRustflags,
            EnvKey::CargoBuildTarget,
            EnvKey::CargoBuildTargetDir,
            EnvKey::CargoNetOffline,
            EnvKey::CargoTargetDir,
            EnvKey::ForgeArtifactDownloadToken,
            EnvKey::ForgeNodeCache,
            EnvKey::GhToken,
            EnvKey::GithubToken,
            EnvKey::Rustc,
            EnvKey::RustupToolchain,
            EnvKey::SoldrForgeWorkerBuild,
            EnvKey::SoldrGithubToken,
            EnvKey::SoldrRemoteBuild,
            EnvKey::SoldrRemoteOnly,
            EnvKey::SoldrRouteAcquireCeilingMs,
            EnvKey::SoldrScope,
            EnvKey::SoldrSnapshotRemoteToken,
            EnvKey::ZccacheCacheDir,
        ] {
            command.env_remove_key(key);
        }
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        output_with_live_stderr(self.command().args(args))
    }

    fn assert_local_artifact(&self) {
        let host = soldr_cli::core::TargetTriple::detect_in_dir(&self.worktree)
            .expect("host triple")
            .triple();
        let host_profile = self.worktree.join("target/debug");
        let target_profile = self.worktree.join("target").join(&host).join("debug");
        assert!(
            has_contributor_rlib(&host_profile) || has_contributor_rlib(&target_profile),
            "expected compiled contributor rlib under {} or {}",
            host_profile.display(),
            target_profile.display(),
        );
    }
}

fn has_contributor_rlib(profile: &Path) -> bool {
    // New Cargo layouts put the library only in the per-unit output directory.
    profile.join("libcontributor.rlib").is_file()
        || fs::read_dir(profile.join("build/contributor"))
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .any(|unit| {
                let hash = unit.file_name();
                let Some(hash) = hash.to_str() else {
                    return false;
                };
                unit.path()
                    .join("out")
                    .join(format!("libcontributor-{hash}.rlib"))
                    .is_file()
            })
}

/// Like [`Command::output`], but also copies the child's stderr to this
/// process's own as it arrives. Nextest keeps what a killed test wrote, so a
/// timeout shows how far the build got and what it was waiting for.
fn output_with_live_stderr(command: &mut Command) -> Output {
    let started = Instant::now();
    let mut child = command
        .env_key(EnvKey::SoldrStartupTrace, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run soldr");
    let pipe = child.stderr.take().expect("stderr pipe");
    let copier = std::thread::spawn(move || {
        let mut collected = Vec::new();
        for line in BufReader::new(pipe).split(b'\n') {
            let mut line = line.expect("read stderr");
            line.push(b'\n');
            let elapsed = started.elapsed().as_secs_f32();
            let mut live = std::io::stderr().lock();
            let _ = write!(live, "[{elapsed:7.2}s] ");
            let _ = live.write_all(&line);
            collected.extend(line);
        }
        collected
    });
    let mut output = child.wait_with_output().expect("wait for soldr");
    output.stderr = copier.join().expect("copy stderr");
    output
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn plain_build_uses_local_cache_without_registration_or_credentials() {
    let project = Project::new("contributor-local");
    let output = project.run(&["cargo", "build"]);
    let stderr = stderr(&output);
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr
            .lines()
            .any(|line| line.contains("soldr: cache") && line.contains("MISS")),
        "{stderr}"
    );
    project.assert_local_artifact();
}

#[test]
fn opted_in_build_warns_once_when_the_paired_worker_is_missing() {
    let project = Project::new("contributor-fallback");
    let output = output_with_live_stderr(
        project
            .command()
            .args(["cargo", "build"])
            .env_key(EnvKey::SoldrRemoteBuild, "1"),
    );
    let stderr = stderr(&output);
    assert!(output.status.success(), "{stderr}");
    assert_eq!(
        stderr
            .lines()
            .filter(|line| line.contains("Forge CI worker unavailable")
                && line.contains("registration is missing")
                && line.contains("building locally"))
            .count(),
        1,
        "{stderr}"
    );
    project.assert_local_artifact();
}

#[test]
fn strict_lint_names_the_missing_registration_and_local_opt_out() {
    let project = Project::new("contributor-strict");
    for use_flag in [true, false] {
        let mut command = project.command();
        command.args(["lint", "rust", "--host-only"]);
        if use_flag {
            command.arg("--remote-only");
        } else {
            command.env_key(EnvKey::SoldrRemoteOnly, "1");
        }
        let output = command.output().expect("run strict lint");
        let stderr = stderr(&output);
        assert!(!output.status.success(), "{stderr}");
        for diagnostic in [
            "Forge CI registration is missing",
            "soldr pair",
            "omit --remote-only and unset SOLDR_REMOTE_ONLY",
        ] {
            assert!(stderr.contains(diagnostic), "{stderr}");
        }
        assert!(!project.worktree.join("target").exists());
    }
}

#[test]
fn strict_lint_fails_when_registered_worker_discovery_is_unavailable() {
    let project = Project::new("contributor-strict-no-worker");
    let cache = project.root.join("cache");
    fs::create_dir_all(&cache).expect("create cache root");
    fs::write(cache.join("forge-ci-registration"), "fixture-registration")
        .expect("write registration fixture");
    let output = project
        .command()
        .args(["lint", "rust", "--host-only", "--remote-only"])
        .env_key(EnvKey::SoldrTestNoNetwork, "1")
        .output()
        .expect("run strict lint with Forge CI unavailable");
    let stderr = stderr(&output);
    assert!(!output.status.success(), "{stderr}");
    for diagnostic in [
        "no compatible remote worker available",
        "refusing to build an HTTP client for Forge CI",
        "omit --remote-only and unset SOLDR_REMOTE_ONLY",
    ] {
        assert!(stderr.contains(diagnostic), "{stderr}");
    }
    assert!(!project.worktree.join("target").exists());
}

#[test]
fn unreachable_broker_during_build_fails_fast_and_no_cache_allows_build() {
    let project = Project::new("contributor-broker-loss");
    let disconnected_home = project.root.join("disconnected");
    fs::create_dir_all(&disconnected_home).expect("create home without a broker endpoint");
    write_disconnected_compile(&project.worktree, &disconnected_home);

    let output = project.run(&["cargo", "build"]);
    let stderr = stderr(&output);
    assert!(!output.status.success(), "{stderr}");
    assert!(
        stderr.contains("could not connect to the soldr broker"),
        "{stderr}"
    );
    assert!(stderr.contains("soldr logs paths"), "{stderr}");
    assert!(!stderr.contains("soldr --no-cache"), "{stderr}");
    assert!(
        stderr.contains("nested compile lost its broker"),
        "{stderr}"
    );

    let output = project.run(&["--no-cache", "cargo", "build"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    project.assert_local_artifact();
}

fn write_disconnected_compile(worktree: &Path, disconnected_home: &Path) {
    // The build script itself compiles via the live broker. Route its nested
    // compiler request to an absent endpoint. This models a loss between
    // compiles with no signals and works for Unix sockets and Windows pipes.
    let disconnected_runtime = disconnected_home.join("runtime");
    fs::create_dir_all(&disconnected_runtime).expect("create disconnected runtime dir");
    fs::write(
        worktree.join("build.rs"),
        format!(
            r#"
fn main() {{
    if let Some(wrapper) = std::env::var_os("RUSTC_WRAPPER") {{
        let rustc = std::env::var_os("RUSTC").expect("resolved compiler");
        let out = std::env::var_os("OUT_DIR").expect("build output directory");
        let started = std::time::Instant::now();
        let status = std::process::Command::new(wrapper)
            .arg(rustc)
            .args(["--crate-name", "nested", "--crate-type", "lib", "src/lib.rs", "--out-dir"])
            .arg(out)
            .env("HOME", {home:?})
            .env("USERPROFILE", {home:?})
            .env("LOCALAPPDATA", {home:?})
            .env("XDG_RUNTIME_DIR", {runtime:?})
            .status()
            .expect("invoke compiler wrapper");
        assert!(started.elapsed() < std::time::Duration::from_secs(15),
            "nested compiler spent too long connecting to its broker");
        assert!(status.success(), "nested compile lost its broker");
    }}
}}
"#,
            home = disconnected_home.to_str().expect("UTF-8 fixture path"),
            runtime = disconnected_runtime
                .to_str()
                .expect("UTF-8 disconnected runtime path"),
        ),
    )
    .expect("write build script");
}
